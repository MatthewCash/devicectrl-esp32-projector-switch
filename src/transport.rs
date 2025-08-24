use core::{net::SocketAddrV4, str::FromStr};

use crate::crypto::{CryptoContext, ecdsa_sign, ecdsa_verify};
use crate::{DEVICE_ID, log_error};
use alloc::vec;
use anyhow::{Context, Result, anyhow, bail};
use defmt::{error, info};
use defmt_rtt as _;
use devicectrl_common::{
    DeviceId, DeviceState, DeviceStateUpdate, UpdateNotification,
    device_types::switch::SwitchState,
    protocol::simple::{DeviceBoundSimpleMessage, SIGNATURE_LEN, ServerBoundSimpleMessage},
};
use embassy_futures::select::{Either, select};
use embassy_net::{Stack, tcp::TcpSocket};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, watch::Receiver};
use embassy_time::{Duration, Timer};
use embedded_io_async::Read;
use esp_backtrace as _;
use esp_hal::gpio::Output;

#[embassy_executor::task]
pub async fn connection_task(
    stack: &'static Stack<'static>,
    switch_pin: &'static mut Output<'static>,
    update_receiver: &'static mut Receiver<'static, CriticalSectionRawMutex, bool, 1>,
    mut crypto: CryptoContext<'static>,
) {
    loop {
        Timer::after(Duration::from_secs(5)).await;
        info!("Reconnecting to server...");

        if let Err(err) = open_connection(stack, switch_pin, update_receiver, &mut crypto).await {
            log_error(&err.context("Failed to handle server loop"));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_connection(
    stack: &'static Stack<'_>,
    power_btn_pin: &mut Output<'static>,
    update_receiver: &mut Receiver<'static, CriticalSectionRawMutex, bool, 1>,
    crypto: &mut CryptoContext<'_>,
) -> Result<()> {
    let mut rx_buffer = [0u8; 4096];
    let mut tx_buffer = [0u8; 4096];

    let mut socket = TcpSocket::new(*stack, &mut rx_buffer, &mut tx_buffer);

    socket.set_keep_alive(Some(Duration::from_secs(60)));
    socket
        .connect(SocketAddrV4::from_str(env!("SERVER_ADDR")).expect("Invalid server address"))
        .await
        .map_err(|e| anyhow!("failed to connect: {:?}", e))?;

    send_identify_message(&mut socket).await?;

    info!("Connected to server!");

    loop {
        let mut len_buf = [0u8; size_of::<u32>()];

        // 🙏 inshallah these are cancel safe
        match select(socket.read(&mut len_buf), update_receiver.changed()).await {
            Either::First(res) => {
                if res.map_err(|err| anyhow!("size recv: {:?}", err))? != size_of::<u32>() {
                    bail!("Length delimiter is not a u32!")
                }

                handle_message(
                    &mut socket,
                    u32::from_be_bytes(len_buf) as usize,
                    power_btn_pin,
                    update_receiver,
                    crypto,
                )
                .await?;
            }
            Either::Second(new_power_state) => {
                defmt::debug!("sending state update: {}", new_power_state);
                send_state_update(
                    &mut socket,
                    DeviceState::Switch(SwitchState {
                        power: new_power_state,
                    }),
                    crypto,
                )
                .await?;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_message(
    socket: &mut TcpSocket<'_>,
    message_len: usize,
    power_btn_pin: &mut Output<'static>,
    update_receiver: &mut Receiver<'static, CriticalSectionRawMutex, bool, 1>,
    crypto: &mut CryptoContext<'_>,
) -> Result<()> {
    let mut buf = vec![0u8; message_len];
    socket
        .read_exact(&mut buf)
        .await
        .map_err(|err| anyhow!("data recv: {:?}", err))?;

    let sig: &[u8; SIGNATURE_LEN] = &buf
        .get(..SIGNATURE_LEN)
        .context("message is not long enough for signature")?
        .try_into()?;

    let data = &buf
        .get(SIGNATURE_LEN..message_len)
        .context("message is not long enough")?;

    if !ecdsa_verify(crypto, data, sig).context("ecdsa verification failed")? {
        bail!("signature does not match!")
    }

    let message: DeviceBoundSimpleMessage = serde_json::from_slice(data)?;
    match message {
        DeviceBoundSimpleMessage::UpdateCommand(update) => {
            if update.device_id.as_str() != DEVICE_ID {
                bail!("Update notification does not match this device id!")
            }

            update_state(power_btn_pin, update_receiver, &update.change_to).await?;
        }
        DeviceBoundSimpleMessage::StateQuery { device_id } => {
            if device_id.as_str() != DEVICE_ID {
                bail!("State query notification does not match this device id!")
            }

            send_state_update(
                socket,
                DeviceState::Switch(SwitchState {
                    power: update_receiver.get().await,
                }),
                crypto,
            )
            .await?;
        }
        _ => error!("Unknown command received!"),
    };

    Ok(())
}

async fn update_state(
    switch_pin: &mut Output<'_>,
    update_receiver: &mut Receiver<'static, CriticalSectionRawMutex, bool, 1>,
    requested_state: &DeviceStateUpdate,
) -> Result<()> {
    let DeviceStateUpdate::Switch(new_state) = requested_state else {
        bail!("Requested state is not a switch state!")
    };

    if let Some(requested_power) = new_state.power {
        if requested_power == update_receiver.get().await {
            info!("Not triggering power update");
            return Ok(());
        }

        info!("Setting power to {}", requested_power);

        if requested_power {
            switch_pin.set_high();
            Timer::after(Duration::from_millis(250)).await;
            switch_pin.set_low();
        } else {
            for _ in 0..60 {
                if update_receiver.get().await == requested_power {
                    return Ok(());
                }

                switch_pin.set_high();
                Timer::after(Duration::from_millis(250)).await;
                switch_pin.set_low();
                Timer::after(Duration::from_millis(250)).await;
                switch_pin.set_high();
                Timer::after(Duration::from_millis(250)).await;
                switch_pin.set_low();

                Timer::after(Duration::from_millis(2500)).await;
            }
            error!("Failed to turn power off after 120 button triggers!");
        }
    }

    Ok(())
}

async fn send_state_update(
    socket: &mut TcpSocket<'_>,
    state: DeviceState,
    crypto: &mut CryptoContext<'_>,
) -> Result<()> {
    let message = ServerBoundSimpleMessage::UpdateNotification(UpdateNotification {
        device_id: DeviceId::from(DEVICE_ID).map_err(|err| anyhow!(err))?,
        reachable: true,
        new_state: state,
    });

    send_message(socket, crypto, &message).await
}

async fn send_identify_message(socket: &mut TcpSocket<'_>) -> Result<()> {
    let mut data = serde_json::to_vec(&ServerBoundSimpleMessage::Identify(
        DeviceId::from(DEVICE_ID).map_err(|e| anyhow!(e))?,
    ))?;

    data.splice(0..0, data.len().to_be_bytes());

    socket
        .write(&data)
        .await
        .map_err(|err| anyhow!("{:?}", err))?;

    Ok(())
}

async fn send_message(
    socket: &mut TcpSocket<'_>,
    crypto: &mut CryptoContext<'_>,
    message: &ServerBoundSimpleMessage,
) -> Result<()> {
    let mut data = serde_json::to_vec(message)?;

    let sig = ecdsa_sign(crypto, &data).context("ecdsa signing failed")?;

    data.splice(0..0, sig);

    data.splice(0..0, data.len().to_be_bytes());

    socket
        .write(&data)
        .await
        .map_err(|err| anyhow!("{:?}", err))?;

    Ok(())
}
