#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::ToString;
use anyhow::Error;
use core::{net::SocketAddrV4, str::FromStr};
use defmt::{error, info, println};
use defmt_rtt as _;
use devicectrl_common::{
    device_types::switch::SwitchPower,
    protocol::simple::esp::{TransportChannels, transport_task},
};
use embassy_executor::Spawner;
use embassy_net::{Runner, Stack, StackResources, StaticConfigV4};
use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex,
    watch::{Receiver, Sender, Watch},
};
use embassy_time::{Duration, Timer};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    ecc::Ecc,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    interrupt::software::SoftwareInterruptControl,
    rng::{Rng, Trng},
    sha::Sha,
    timer::timg::TimerGroup,
};
use esp_radio::wifi::WifiDevice;
use esp_rtos::main;
use esp32_ecdsa::CryptoContext;
use heapless::Vec;
use p256::{
    PublicKey, SecretKey,
    pkcs8::{DecodePrivateKey, DecodePublicKey},
};

use crate::{switch::app_task, wifi::wifi_connection};

mod switch;
mod wifi;

const DEVICE_ID: &str = env!("DEVICE_ID");

macro_rules! mk_static {
    ($t:ty,$val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        #[deny(unused_attributes)]
        let x = STATIC_CELL.uninit().write(($val));
        x
    }};
}

pub fn log_error(err: &Error) {
    error!("Error: {}", err.to_string().as_str());
    println!("Caused by:");

    err.chain().skip(1).enumerate().for_each(|(i, cause)| {
        println!("   {}: {}", i, cause.to_string().as_str());
    })
}

pub const SERVER_PUBLIC_KEY: &[u8] = include_bytes!(env!("SERVER_PUBLIC_KEY_PATH"));
pub const PRIVATE_KEY: &[u8] = include_bytes!(env!("PRIVATE_KEY_PATH"));

#[main]
async fn main(spawner: Spawner) {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::_80MHz));

    esp_alloc::heap_allocator!(size: 72 * 1024);

    let rng = Rng::new();

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // enable internal antenna
    Output::new(peripherals.GPIO3, Level::Low, OutputConfig::default());
    Timer::after(Duration::from_millis(100)).await;
    Output::new(peripherals.GPIO14, Level::Low, OutputConfig::default());

    let esp_radio_ctrl = &*mk_static!(
        esp_radio::Controller<'static>,
        esp_radio::init().expect("Failed to initialize radio controller")
    );

    let (controller, interfaces) =
        esp_radio::wifi::new(esp_radio_ctrl, peripherals.WIFI, Default::default())
            .expect("Failed to initialize wifi controller");

    let config = embassy_net::Config::ipv4_static(StaticConfigV4 {
        address: env!("IP_CIDR").parse().unwrap(),
        gateway: None,
        dns_servers: Vec::new(),
    });

    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    let (stack, runner) = embassy_net::new(
        interfaces.sta,
        config,
        mk_static!(StackResources<3>, StackResources::<3>::new()),
        seed,
    );

    let stack = mk_static!(Stack<'_>, stack);
    let runner = mk_static!(Runner<'_, WifiDevice<'_>>, runner);

    let power_btn_pin = mk_static!(
        Output<'_>,
        Output::new(peripherals.GPIO18, Level::Low, OutputConfig::default())
    );

    let power_led_pin = &mut *mk_static!(
        Input<'_>,
        Input::new(
            peripherals.GPIO20,
            InputConfig::default().with_pull(Pull::Up)
        )
    );

    let crypto = CryptoContext {
        sha: Sha::new(peripherals.SHA),
        ecc: Ecc::new(peripherals.ECC),
        trng: Trng::try_new().expect("Failed to initialize TRNG"),
        secret_key: SecretKey::from_pkcs8_der(PRIVATE_KEY).expect("Failed to decode secret key"),
        server_public_key: PublicKey::from_public_key_der(SERVER_PUBLIC_KEY)
            .expect("Failed to decode server public key"),
    };

    let transport = mk_static!(TransportChannels, TransportChannels::new());

    let device_id =
        devicectrl_common::DeviceId::from(DEVICE_ID).expect("Failed to create device id");

    let server_addr = SocketAddrV4::from_str(env!("SERVER_ADDR")).expect("Invalid server address");

    let update_channel = &*mk_static!(Watch<CriticalSectionRawMutex
        , SwitchPower, 1>, Watch::new());
    let update_sender = &*mk_static!(
        Sender<'_, CriticalSectionRawMutex, SwitchPower, 1>,
        update_channel.sender()
    );
    let update_receiver = &mut *mk_static!(
        Receiver<'_, CriticalSectionRawMutex, SwitchPower, 1>,
        update_channel.receiver().unwrap()
    );

    spawner.spawn(wifi_connection(controller)).unwrap();
    spawner.spawn(net_task(runner)).unwrap();
    spawner
        .spawn(transport_task(
            stack,
            server_addr,
            transport,
            device_id,
            crypto,
        ))
        .unwrap();
    spawner
        .spawn(app_task(power_btn_pin, update_receiver, transport))
        .unwrap();
    spawner
        .spawn(power_monitor(power_led_pin, update_sender))
        .unwrap();
}

#[embassy_executor::task]
async fn net_task(runner: &'static mut Runner<'static, WifiDevice<'static>>) {
    runner.run().await
}

#[embassy_executor::task]
async fn power_monitor(
    power_led_pin: &'static mut Input<'static>,
    update_sender: &'static Sender<'static, CriticalSectionRawMutex, SwitchPower, 1>,
) {
    let get_current_power = |pin: &mut Input<'static>| match pin.level() {
        Level::High => SwitchPower::On,
        Level::Low => SwitchPower::Off,
    };

    update_sender.send(get_current_power(power_led_pin));

    loop {
        power_led_pin.wait_for_any_edge().await;

        let power = power_led_pin.is_low();

        info!("Power update detected: {}", power);
        update_sender.send(get_current_power(power_led_pin));
    }
}
