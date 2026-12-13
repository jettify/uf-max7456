#![no_std]
#![no_main]

//! Run OSD hardware self-tests on the TBS Lucid H7, then display a completion message.

#[macro_use]
mod fmt;

use defmt::Debug2Format;
use embassy_executor::Spawner;
use embassy_time::Delay;
use embassy_time::Duration;
use embassy_time::Instant;
use embassy_time::Timer;
use embedded_hal_async::spi::SpiDevice;
use embedded_hal_bus::spi::ExclusiveDevice;
use tbs_lucid_h7_bsp as bsp;
use uf_max7456::registers;
use uf_max7456::BackgroundMode;
use uf_max7456::Config;
use uf_max7456::Configured;
use uf_max7456::Error;
use uf_max7456::FlushState;
use uf_max7456::Max7456Async;
use uf_max7456::VideoMode;
use uf_max7456::GLYPH_BYTES;
use {defmt_rtt as _, panic_probe as _};

const STALL_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const DISPLAY_CHUNK_CELLS: usize = 64;

const GLYPH_ROW_BYTES: usize = 3;
const PIXELS_PER_BYTE: usize = 4;
const GLYPH_WIDTH: usize = GLYPH_ROW_BYTES * PIXELS_PER_BYTE;

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let peripherals = bsp::hal::init(bsp::config());
    let board = bsp::Board::new(peripherals);

    let mut spi_config = bsp::hal::spi::Config::default();
    spi_config.frequency = bsp::hal::time::mhz(8);

    let osd_spi = board.osd.new_spi(spi_config);
    let cs = bsp::hal::gpio::Output::new(
        osd_spi.cs,
        bsp::hal::gpio::Level::High,
        bsp::hal::gpio::Speed::Low,
    );
    let Ok(spi) = ExclusiveDevice::new_no_delay(osd_spi.spi, cs);

    let config = Config::auto();
    let mut delay = Delay;
    let mut osd = match Max7456Async::new(spi).init(&mut delay, config).await {
        Ok(osd) => osd,
        Err(init_error) => {
            error!("OSD init failed: {:?}", Debug2Format(&init_error.error));
            loop {
                Timer::after_secs(1).await;
            }
        }
    };

    log_osd_status(&mut osd).await;
    run_self_tests(&mut osd, &mut delay, config).await;
    show_completion_screen(&mut osd, &mut delay).await;
}

async fn run_self_tests<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    delay: &mut Delay,
    startup_config: Config,
) {
    let mut summary = TestSummary::default();

    summary.record(
        "Register round-trips",
        test_register_roundtrips(osd, startup_config).await,
    );

    // Exercise the same display operations with both SPI write strategies.
    let batching_at_startup = osd.display_write_batching();
    osd.set_display_write_batching(false);
    summary.record(
        "VRAM clear and readback (unbatched)",
        test_vram_readback(osd).await,
    );

    osd.set_display_write_batching(true);
    summary.record(
        "VRAM clear and readback (batched)",
        test_vram_readback(osd).await,
    );
    osd.set_display_write_batching(batching_at_startup);

    summary.record("NVM glyph read ('A')", test_nvm_glyph(osd, b'A').await);
    summary.record(
        "Stall detection and recovery",
        test_stall_recovery(osd, delay).await,
    );

    info!(
        "OSD self-test complete with {} passed and {} failed",
        summary.passed, summary.failed
    );
}

async fn log_osd_status<SPI: SpiDevice>(osd: &mut Max7456Async<SPI, Configured>) {
    let state = osd.state();
    info!(
        "OSD ready: {:?}, mode={:?}, {}x{} (VM0=0x{:02x}, VM1=0x{:02x}, DMM=0x{:02x})",
        state.device_type,
        state.video_mode,
        state.geometry.columns(),
        state.geometry.rows(),
        state.vm0,
        state.vm1,
        state.dmm
    );

    match osd.read_status().await {
        Ok(status) => info!(
            "STAT=0x{:02x} (LOS={}, PAL={}, NTSC={}, NVR_BUSY={})",
            status.raw(),
            status.video_lost(),
            status.pal(),
            status.ntsc(),
            status.nvr_busy()
        ),
        Err(err) => error!("OSD status read failed: {:?}", Debug2Format(&err)),
    }
}

async fn show_completion_screen<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    delay: &mut Delay,
) -> ! {
    let mut screen = osd.screen();
    unwrap!(screen.write_bytes(0, 0, b"UF-MAX7456"));
    unwrap!(screen.write_bytes(0, 1, b"SELF-TEST DONE"));

    let mut next_stall_check = Instant::now() + STALL_CHECK_INTERVAL;
    loop {
        if Instant::now() >= next_stall_check {
            let recovery = osd.reinit_if_stalled(delay).await;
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

        match osd.flush_chunk(&screen, DISPLAY_CHUNK_CELLS).await {
            Ok(FlushState::Partial) => Timer::after_millis(20).await,
            Ok(FlushState::Complete | FlushState::NoChange) => Timer::at(next_stall_check).await,
            Err(err) => {
                error!("OSD flush failed: {:?}", Debug2Format(&err));
                Timer::after_secs(1).await;
            }
        }
    }
}

#[derive(Default)]
struct TestSummary {
    passed: u8,
    failed: u8,
}

impl TestSummary {
    fn record<E: core::fmt::Debug>(&mut self, name: &str, result: Result<bool, Error<E>>) {
        match result {
            Ok(true) => {
                self.passed += 1;
                info!("[PASS] {}", name);
            }
            Ok(false) => {
                self.failed += 1;
                error!("[FAIL] {}", name);
            }
            Err(err) => {
                self.failed += 1;
                error!("[FAIL] {}: {:?}", name, Debug2Format(&err));
            }
        }
    }
}

async fn test_register_roundtrips<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    startup_config: Config,
) -> Result<bool, Error<SPI::Error>> {
    let startup_mode = osd.state().video_mode;
    let checks = check_registers(osd).await;

    // Restore the startup mode first so auto detection has the original fallback.
    let restore = restore_startup_config(osd, startup_config, startup_mode).await;
    if let (Err(_), Err(err)) = (&checks, &restore) {
        error!(
            "Restoring startup OSD settings failed: {:?}",
            Debug2Format(err)
        );
    }
    let passed = checks?;
    restore?;
    Ok(passed)
}

async fn restore_startup_config<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    config: Config,
    startup_mode: VideoMode,
) -> Result<(), Error<SPI::Error>> {
    osd.set_osd_enabled(config.osd_enabled).await?;
    osd.set_video_mode(startup_mode).await?;
    osd.set_video_mode(config.video_mode).await?;
    osd.set_brightness(config.black_level, config.white_level)
        .await?;
    osd.set_offsets(config.h_offset, config.v_offset).await?;
    osd.set_background(config.background_mode, config.background_gray)
        .await?;
    osd.set_invert(config.invert).await
}

async fn check_registers<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
) -> Result<bool, Error<SPI::Error>> {
    let mut passed = true;

    // Brightness: black=1, white=3 -> (1 << 2) | (3 - 3) = 0x04
    osd.set_brightness(1, 3).await?;
    let rb0 = osd.raw_read_register(registers::RB0).await? & 0x0f;
    let rb15 = osd.raw_read_register(registers::RB15).await? & 0x0f;
    if rb0 != 0x04 || rb15 != 0x04 {
        error!(
            "Brightness readback mismatch: RB0=0x{:02x}, RB15=0x{:02x}",
            rb0, rb15
        );
        passed = false;
    }

    // Offsets: h=4 -> HOS=28 (32-4), v=-3 -> VOS=19 (16-(-3))
    osd.set_offsets(4, -3).await?;
    let hos = osd.raw_read_register(registers::HOS).await? & 0x3f;
    let vos = osd.raw_read_register(registers::VOS).await? & 0x1f;
    if hos != 28 || vos != 19 {
        error!("Offset readback mismatch: HOS={}, VOS={}", hos, vos);
        passed = false;
    }

    // Background mode & gray level
    osd.set_background(BackgroundMode::Gray, 5).await?;
    let vm1 = osd.raw_read_register(registers::VM1).await?;
    if vm1 != osd.state().vm1 {
        error!(
            "VM1 mismatch: got 0x{:02x}, expected 0x{:02x}",
            vm1,
            osd.state().vm1
        );
        passed = false;
    }

    // Invert
    osd.set_invert(true).await?;
    let dmm = osd.raw_read_register(registers::DMM).await?;
    if dmm & registers::DMM_INVERT_PIXEL_COLOR == 0 {
        error!("DMM invert bit not set: 0x{:02x}", dmm);
        passed = false;
    }

    // OSD enable toggle
    osd.set_osd_enabled(false).await?;
    let vm0_off = osd.raw_read_register(registers::VM0).await?;
    osd.set_osd_enabled(true).await?;
    let vm0_on = osd.raw_read_register(registers::VM0).await?;
    if vm0_off & registers::VM0_OSD_ENABLE != 0 || vm0_on & registers::VM0_OSD_ENABLE == 0 {
        error!(
            "OSD enable toggle mismatch: off=0x{:02x}, on=0x{:02x}",
            vm0_off, vm0_on
        );
        passed = false;
    }

    for (mode, expected_pal_bit, expected_rows) in [
        (VideoMode::Ntsc, registers::VM0_VIDEO_MODE_NTSC, 13),
        (VideoMode::Pal, registers::VM0_VIDEO_MODE_PAL, 16),
    ] {
        osd.set_video_mode(mode).await?;
        let vm0 = osd.raw_read_register(registers::VM0).await?;
        let rows = osd.geometry().rows();
        if vm0 & registers::VM0_VIDEO_MODE_PAL != expected_pal_bit || rows != expected_rows {
            error!(
                "{:?} mode readback mismatch: VM0=0x{:02x}, rows={} (expected {})",
                mode, vm0, rows, expected_rows
            );
            passed = false;
        }
    }

    Ok(passed)
}

async fn test_vram_readback<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
) -> Result<bool, Error<SPI::Error>> {
    let heading = b"UF-MAX7456 VRAM OK";
    let test_pattern = b"HELLO OSD 1234567890";
    let mut screen = osd.screen();
    screen.write_bytes(0, 0, heading)?;
    screen.write_bytes(0, 1, test_pattern)?;
    // Force SPI writes even if a previous test left the same pattern on screen.
    osd.invalidate_display();
    osd.flush(&screen).await?;

    let heading_matches = verify_vram_bytes(osd, 0, 0, heading).await?;
    let pattern_matches = verify_vram_bytes(osd, 0, 1, test_pattern).await?;

    // Clear a cell that was just written so a no-op clear cannot pass.
    osd.clear_display().await?;
    let cleared = read_vram_cell(osd, 0).await?;
    if cleared != 0 {
        error!("clear_display left 0x{:02x} in the first cell", cleared);
    }

    Ok(heading_matches && pattern_matches && cleared == 0)
}

async fn read_vram_cell<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    index: u16,
) -> Result<u8, Error<SPI::Error>> {
    let [high, low] = index.to_be_bytes();
    osd.raw_write_register(registers::DMAH, high & 0x01).await?;
    osd.raw_write_register(registers::DMAL, low).await?;
    osd.raw_read_register(registers::DMDO).await
}

async fn verify_vram_bytes<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    x: u8,
    y: u8,
    expected: &[u8],
) -> Result<bool, Error<SPI::Error>> {
    let start = osd.position(x, y)?.index();
    for (offset, &expected_byte) in expected.iter().enumerate() {
        let actual = read_vram_cell(osd, start + offset as u16).await?;
        if actual != expected_byte {
            error!(
                "VRAM mismatch at ({}, {})+{}: expected 0x{:02x}, got 0x{:02x}",
                x, y, offset, expected_byte, actual
            );
            return Ok(false);
        }
    }
    Ok(true)
}

async fn test_nvm_glyph<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    index: u8,
) -> Result<bool, Error<SPI::Error>> {
    let saved_vm0 = osd.raw_read_register(registers::VM0).await?;
    let glyph = read_nvm_glyph(osd, index, saved_vm0).await;
    // Restore the overlay even if the read failed.
    let restore = osd.raw_write_register(registers::VM0, saved_vm0).await;

    let glyph = glyph?;
    restore?;
    log_glyph_ascii(index, &glyph);
    Ok(true)
}

async fn read_nvm_glyph<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    index: u8,
    vm0: u8,
) -> Result<[u8; GLYPH_BYTES], Error<SPI::Error>> {
    // Character NVM access requires the overlay to be disabled.
    osd.raw_write_register(registers::VM0, vm0 & !registers::VM0_OSD_ENABLE)
        .await?;
    Timer::after_micros(30).await;

    // Copy the selected glyph from NVM into character memory before reading it.
    wait_nvr_idle(osd).await?;
    osd.raw_write_register(registers::CMAH, index).await?;
    osd.raw_write_register(registers::CMM, registers::CMM_READ_NVR)
        .await?;
    wait_nvr_idle(osd).await?;

    let mut glyph = [0; GLYPH_BYTES];
    for (offset, byte) in glyph.iter_mut().enumerate() {
        osd.raw_write_register(registers::CMAL, offset as u8)
            .await?;
        *byte = osd.raw_read_register(registers::CMDO).await?;
    }
    Ok(glyph)
}

async fn wait_nvr_idle<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
) -> Result<(), Error<SPI::Error>> {
    for attempt in 0..50 {
        if attempt != 0 {
            Timer::after_millis(1).await;
        }
        if !osd.read_status().await?.nvr_busy() {
            return Ok(());
        }
    }
    Err(Error::NvrBusyTimeout)
}

fn log_glyph_ascii(index: u8, glyph: &[u8; GLYPH_BYTES]) {
    info!("NVM glyph 0x{:02x} ('{}'):", index, index as char);
    for row in glyph.chunks_exact(GLYPH_ROW_BYTES) {
        let mut line = [b' '; GLYPH_WIDTH];
        for (&byte, pixels) in row.iter().zip(line.chunks_exact_mut(PIXELS_PER_BYTE)) {
            // Pixels occupy two bits each, starting at the most significant pair.
            for (pixel, shift) in pixels.iter_mut().zip([6, 4, 2, 0]) {
                *pixel = match (byte >> shift) & 0b11 {
                    0b00 => b'.', // black
                    0b10 => b'#', // white
                    _ => b' ',    // transparent
                };
            }
        }
        if let Ok(row_text) = core::str::from_utf8(&line) {
            info!("  |{}|", row_text);
        }
    }
}

async fn test_stall_recovery<SPI: SpiDevice>(
    osd: &mut Max7456Async<SPI, Configured>,
    delay: &mut Delay,
) -> Result<bool, Error<SPI::Error>> {
    // Reset the chip directly so the driver must detect the lost configuration.
    osd.raw_write_register(registers::VM0, registers::VM0_RESET)
        .await?;
    Timer::after_micros(200).await;

    let recovered = osd.reinit_if_stalled(delay).await?;
    let vm0 = osd.raw_read_register(registers::VM0).await?;
    let vm0_ok = (vm0 & 0x7f) == (osd.state().vm0 & 0x7f);
    if !recovered || !vm0_ok {
        error!(
            "Stall recovery mismatch: recovered={}, VM0=0x{:02x} (expected 0x{:02x})",
            recovered,
            vm0,
            osd.state().vm0
        );
        return Ok(false);
    }

    // Second check right away should report no stall.
    if osd.reinit_if_stalled(delay).await? {
        error!("Unexpected stall reported immediately after recovery");
        return Ok(false);
    }
    Ok(true)
}
