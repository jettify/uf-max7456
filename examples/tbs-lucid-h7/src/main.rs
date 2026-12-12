#![no_std]
#![no_main]

#[macro_use]
mod fmt;

use defmt::Debug2Format;
use embassy_executor::Spawner;
use embassy_time::Delay;
use embassy_time::Duration;
use embassy_time::Instant;
use embassy_time::Timer;
use embedded_hal_bus::spi::ExclusiveDevice;
use tbs_lucid_h7_bsp as bsp;
use uf_max7456::Config;
use uf_max7456::FlushState;
use uf_max7456::Max7456Async;
use {defmt_rtt as _, panic_probe as _};

const STALL_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let p = bsp::hal::init(bsp::config());
    let board = bsp::Board::new(p);

    let mut spi_config = bsp::hal::spi::Config::default();
    spi_config.frequency = bsp::hal::time::mhz(8);

    let osd = board.osd.new_spi(spi_config);
    let cs = bsp::hal::gpio::Output::new(
        osd.cs,
        bsp::hal::gpio::Level::High,
        bsp::hal::gpio::Speed::Low,
    );
    let Ok(spi) = ExclusiveDevice::new_no_delay(osd.spi, cs);

    let config = unwrap!(Config::auto().with_brightness(0, 2));
    let mut delay = Delay;
    let mut osd = match Max7456Async::new(spi).init(&mut delay, config).await {
        Ok(osd) => osd,
        Err(err) => {
            error!("OSD init failed: {:?}", Debug2Format(&err.error));
            loop {
                Timer::after_secs(1).await;
            }
        }
    };

    let state = osd.state();
    info!(
        "OSD ready: {:?}, mode={:?}, {}x{}",
        state.device_type,
        state.video_mode,
        state.geometry.columns(),
        state.geometry.rows()
    );

    let mut screen = osd.screen();
    unwrap!(screen.write_bytes(0, 0, b"UF-MAX7456"));
    unwrap!(screen.write_bytes(0, 1, b"HELLO OSD"));

    let mut next_stall_check = Instant::now() + STALL_CHECK_INTERVAL;
    loop {
        if Instant::now() >= next_stall_check {
            let recovery = osd.reinit_if_stalled(&mut delay).await;
            next_stall_check = Instant::now() + STALL_CHECK_INTERVAL;
            match recovery {
                Ok(true) => info!("OSD recovered from a stall"),
                Ok(false) => {}
                Err(err) => {
                    error!("OSD stall check failed: {:?}", Debug2Format(&err));
                    Timer::at(next_stall_check).await;
                    continue;
                }
            }
        }

        match osd.flush_chunk(&screen, 64).await {
            Ok(FlushState::Partial) => Timer::after_millis(20).await,
            Ok(FlushState::Complete | FlushState::NoChange) => Timer::at(next_stall_check).await,
            Err(err) => {
                error!("OSD flush failed: {:?}", Debug2Format(&err));
                Timer::after_secs(1).await;
            }
        }
    }
}
