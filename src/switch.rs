use defmt::{error, info, warn};
use devicectrl_common::{
    DeviceId, DeviceState,
    device_types::switch::{SwitchPower, SwitchState},
    protocol::simple::{
        DeviceBoundSimpleMessage, ServerBoundSimpleMessage,
        esp::{TransportChannels, TransportEvent},
    },
    updates::AttributeUpdate,
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, watch::Receiver};
use embassy_time::{Duration, Timer};
use esp_hal::gpio::{Level, Output};

use crate::log_error;

#[embassy_executor::task]
pub async fn app_task(
    switch_pin: &'static mut Output<'static>,
    update_receiver: &'static mut Receiver<'static, CriticalSectionRawMutex, SwitchPower, 1>,
    transport: &'static TransportChannels,
) {
    loop {
        match transport.incoming.receive().await {
            TransportEvent::Connected => {
                info!("Connected to server!");

                // This isn't required, but it's nice to tell the server our initial state
                transport
                    .outgoing
                    .send(ServerBoundSimpleMessage::UpdateNotification(
                        devicectrl_common::UpdateNotification {
                            device_id: DeviceId::from(crate::DEVICE_ID).unwrap(),
                            reachable: true,
                            new_state: DeviceState::Switch(SwitchState {
                                power: match switch_pin.output_level() {
                                    Level::High => SwitchPower::On,
                                    Level::Low => SwitchPower::Off,
                                },
                            }),
                        },
                    ))
                    .await;
            }
            TransportEvent::Error(err) => {
                log_error(&err);
            }
            TransportEvent::Message(DeviceBoundSimpleMessage::UpdateCommand(update)) => {
                if update.device_id.as_str() != crate::DEVICE_ID {
                    warn!(
                        "Received update command for different device {}!",
                        update.device_id.as_str()
                    );
                    continue;
                }

                let AttributeUpdate::Power(requested_power) = update.update else {
                    warn!("Received unsupported attribute update, ignoring");
                    continue;
                };

                if requested_power == update_receiver.get().await {
                    info!("Not triggering power update");
                    continue;
                }

                info!(
                    "Setting power to [{}]",
                    match requested_power {
                        SwitchPower::On => "On",
                        SwitchPower::Off => "Off",
                    }
                );

                if let SwitchPower::On = requested_power {
                    switch_pin.set_high();
                    Timer::after(Duration::from_millis(250)).await;
                    switch_pin.set_low();
                } else {
                    let mut success = false;
                    for _ in 0..15 {
                        if update_receiver.get().await == requested_power {
                            success = true;
                            break;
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
                    if !success {
                        error!("Failed to turn power off after 30 button triggers!");
                    }
                }

                transport
                    .outgoing
                    .send(ServerBoundSimpleMessage::UpdateNotification(
                        devicectrl_common::UpdateNotification {
                            device_id: DeviceId::from(crate::DEVICE_ID).unwrap(),
                            reachable: true,
                            new_state: DeviceState::Unknown,
                        },
                    ))
                    .await;
            }
            TransportEvent::Message(DeviceBoundSimpleMessage::StateQuery { device_id }) => {
                if device_id.as_str() != crate::DEVICE_ID {
                    warn!(
                        "Received state query for different device {}!",
                        device_id.as_str()
                    );
                    continue;
                }

                transport
                    .outgoing
                    .send(ServerBoundSimpleMessage::UpdateNotification(
                        devicectrl_common::UpdateNotification {
                            device_id,
                            reachable: true,
                            new_state: DeviceState::Unknown,
                        },
                    ))
                    .await;
            }
            _ => {}
        }
    }
}
