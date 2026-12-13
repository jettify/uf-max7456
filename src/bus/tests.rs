extern crate std;

use super::encoding::brightness_register;
use super::encoding::dmm_value;
use super::encoding::offset_writes;
use super::encoding::vm0_value;
use super::encoding::vm1_value;
use super::*;
use embedded_hal::spi::Operation as BlockingOperation;
use embedded_hal::spi::SpiDevice as BlockingSpiDevice;
use embedded_hal_async::spi::Operation as AsyncOperation;
use embedded_hal_async::spi::SpiDevice as AsyncSpiDevice;

use super::encoding::detected_video_mode;
use crate::config::BackgroundMode;
use crate::config::Config;
use crate::config::MAX_SCREEN_CELLS;
use crate::config::VideoMode;
use crate::error::ConfigError;
use crate::error::ConfigField;
use crate::error::Error;
use crate::error::ScreenError;
use crate::registers;
use crate::screen::FlushState;
use crate::screen::Screen;
use embedded_hal::delay::DelayNs as BlockingDelayNs;
use embedded_hal_async::delay::DelayNs as AsyncDelayNs;
use embedded_hal_mock::eh1::delay::CheckedDelay;
use embedded_hal_mock::eh1::spi::Mock as SpiMock;
use embedded_hal_mock::eh1::spi::Transaction as SpiTransaction;
use std::vec;
use std::vec::Vec;

#[derive(Default)]
struct NoopDelay;

impl BlockingDelayNs for NoopDelay {
    fn delay_ns(&mut self, _ns: u32) {}
}

#[derive(Default)]
struct AsyncNoopDelay;
impl AsyncDelayNs for AsyncNoopDelay {
    async fn delay_ns(&mut self, _ns: u32) {}
}

#[test]
fn test_basic_blocking() {
    let expectations: &[SpiTransaction<u8>] = &[];
    let spi = SpiMock::new(expectations);

    let driver = Max7456Blocking::new(spi);
    let mut spi = driver.release();
    spi.done();
}
#[futures_test::test]
async fn test_basic_async() {
    let expectations: &[SpiTransaction<u8>] = &[];
    let spi = SpiMock::new(expectations);

    let driver = Max7456Async::new(spi);
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_invalid_config_blocking_returns_driver_without_io() {
    let config = Config {
        white_level: 4,
        ..test_config()
    };
    let driver = Max7456Blocking::new(SpiMock::new(&[]));
    let mut delay = CheckedDelay::new(&[]);

    let (driver, error) = driver.init(&mut delay, config).unwrap_err().into_parts();
    assert_eq!(
        error,
        Error::Config(ConfigError::out_of_range(ConfigField::WhiteLevel, 0, 3, 4))
    );
    driver.release().done();
    delay.done();
}

#[futures_test::test]
async fn test_invalid_config_async_returns_driver_without_io() {
    let config = Config {
        h_offset: -33,
        ..test_config()
    };
    let driver = Max7456Async::new(SpiMock::new(&[]));
    let mut delay = CheckedDelay::new(&[]);

    let (driver, error) = driver
        .init(&mut delay, config)
        .await
        .unwrap_err()
        .into_parts();
    assert_eq!(
        error,
        Error::Config(ConfigError::out_of_range(
            ConfigField::HOffset,
            -32,
            31,
            -33
        ))
    );
    driver.release().done();
    delay.done();
}

#[test]
fn test_zero_reset_poll_max_tries_rejected_without_io() {
    let config = Config {
        reset_poll_max_tries: 0,
        ..test_config()
    };
    let driver = Max7456Blocking::new(SpiMock::new(&[]));
    let mut delay = CheckedDelay::new(&[]);

    let (driver, error) = driver.init(&mut delay, config).unwrap_err().into_parts();
    assert_eq!(
        error,
        Error::Config(ConfigError::out_of_range(
            ConfigField::ResetPollMaxTries,
            1,
            i32::from(u16::MAX),
            0
        ))
    );
    driver.release().done();
    delay.done();
}

#[test]
fn test_init_error_converts_into_error_and_formats() {
    let config = Config {
        white_level: 4,
        ..test_config()
    };
    let driver = Max7456Blocking::new(SpiMock::new(&[]));
    let mut delay = CheckedDelay::new(&[]);

    let mut init_err = driver.init(&mut delay, config).unwrap_err();
    let formatted = std::format!("{init_err}");
    assert!(formatted.contains("white_level"));
    init_err.driver.bus().done();
    let err: Error<_> = init_err.into();
    assert_eq!(
        err,
        Error::Config(ConfigError::out_of_range(ConfigField::WhiteLevel, 0, 3, 4))
    );
    delay.done();
}

#[test]
fn test_init_at7456e_blocking() {
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let mut driver = driver.init(&mut delay, test_config()).unwrap();
    let state = driver.state();
    assert_eq!(state.device_type, DeviceType::At7456e);
    assert_eq!(state.video_mode, VideoMode::Pal);
    assert_eq!(state.geometry, VideoMode::Pal.geometry().unwrap());
    let status: Result<Status, Error<_>> = driver.read_status();
    assert!(status.unwrap().nvr_busy());
    let mut spi = driver.release();
    spi.done();
}

#[futures_test::test]
async fn test_init_at7456e_async() {
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    let spi = SpiMock::new(&expectations);
    let driver = Max7456Async::new(spi);
    let mut delay = AsyncNoopDelay;
    let mut driver = driver.init(&mut delay, test_config()).await.unwrap();
    let state = driver.state();
    assert_eq!(state.device_type, DeviceType::At7456e);
    assert_eq!(state.geometry.len(), 480);
    let status: Result<Status, Error<_>> = driver.read_status().await;
    assert!(status.unwrap().nvr_busy());
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_init_max7456_blocking() {
    let expectations = init_success_expectations(0);
    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let driver = driver.init(&mut delay, test_config()).unwrap();
    let state = driver.state();
    assert_eq!(state.device_type, DeviceType::Max7456);
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_glyph_upload_waits_for_busy_and_restores_video_mode() {
    let mut expectations = init_success_expectations(0);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let pixels = core::array::from_fn(|offset| 255 - offset as u8);
    push_read(
        &mut expectations,
        registers::DMM,
        registers::DMM_CLEAR_DISPLAY,
    );
    push_glyph_program(&mut expectations, vm0, 255, 0, &pixels);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);
    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, test_config())
        .unwrap();
    assert_eq!(
        driver.write_glyph(&mut NoopDelay, 256, &pixels),
        Err(Error::GlyphOutOfRange {
            index: 256,
            slots: 256
        })
    );
    assert_eq!(
        driver.write_glyphs(&mut NoopDelay, 255, &[pixels, pixels]),
        Err(Error::GlyphOutOfRange {
            index: 256,
            slots: 256
        })
    );
    driver.write_glyph(&mut NoopDelay, 255, &pixels).unwrap();
    driver.release().done();
}

#[test]
fn test_glyph_batch_crosses_bank_boundary_with_one_overlay_disable() {
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let first = [0x55; GLYPH_BYTES];
    let second = [0xAA; GLYPH_BYTES];
    push_glyph_program(&mut expectations, vm0, 255, 0, &first);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);
    push_glyph_data(&mut expectations, 0, registers::CMAL_CA8_BIT, &second);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);

    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, test_config())
        .unwrap();
    driver.write_glyphs(&mut NoopDelay, u16::MAX, &[]).unwrap();
    assert_eq!(
        driver.write_glyphs(&mut NoopDelay, 511, &[first, second]),
        Err(Error::GlyphOutOfRange {
            index: 512,
            slots: 512
        })
    );
    driver
        .write_glyphs(&mut NoopDelay, 255, &[first, second])
        .unwrap();
    driver.release().done();
}

#[futures_test::test]
async fn test_glyph_batch_recovers_after_cancellation_between_glyphs() {
    use core::future::Future;
    use core::future::pending;
    use core::pin::pin;
    use core::task::Context;
    use core::task::Waker;

    struct PauseWhileBusy;
    impl AsyncDelayNs for PauseWhileBusy {
        async fn delay_ns(&mut self, ns: u32) {
            if ns == 1_000_000 {
                pending::<()>().await;
            }
        }
    }

    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let pixels = [0x55; GLYPH_BYTES];
    let glyphs = [pixels, [0xAA; GLYPH_BYTES]];
    push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
    push_glyph_program(&mut expectations, vm0, 1, 0x40, &pixels);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);
    push_display_byte(&mut expectations, 0, b'A');
    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, test_config())
        .await
        .unwrap();
    let screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    let mut delay = PauseWhileBusy;
    {
        let mut upload = pin!(driver.write_glyphs(&mut delay, 257, &glyphs));
        let mut context = Context::from_waker(Waker::noop());
        assert!(upload.as_mut().poll(&mut context).is_pending());
    }

    assert_eq!(driver.write_char(0, 0, b'A').await, Err(Error::NvrBusy));
    assert!(!driver.is_synced(&screen));
    assert_eq!(
        driver.flush_chunk(&screen, 0).await.unwrap(),
        FlushState::Partial
    );
    driver.write_char(0, 0, b'A').await.unwrap();
    driver.release().done();
}

#[futures_test::test]
async fn test_flush_restores_pending_vm0_without_redrawing() {
    use core::future::Future;
    use core::future::pending;
    use core::pin::pin;
    use core::task::Context;
    use core::task::Waker;

    struct PauseWhileBusy;
    impl AsyncDelayNs for PauseWhileBusy {
        async fn delay_ns(&mut self, ns: u32) {
            if ns == 1_000_000 {
                pending::<()>().await;
            }
        }
    }

    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let pixels = [0x55; GLYPH_BYTES];
    let glyphs = [pixels, [0xAA; GLYPH_BYTES]];
    push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
    push_glyph_program(&mut expectations, vm0, 1, 0x40, &pixels);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);

    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, test_config())
        .await
        .unwrap();
    let screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    let mut delay = PauseWhileBusy;
    {
        let mut upload = pin!(driver.write_glyphs(&mut delay, 257, &glyphs));
        let mut context = Context::from_waker(Waker::noop());
        assert!(upload.as_mut().poll(&mut context).is_pending());
    }

    assert!(!driver.is_synced(&screen));
    assert_eq!(
        driver.flush_chunk(&screen, 0).await.unwrap(),
        FlushState::Partial
    );
    assert_eq!(driver.flush_next(&screen).await, Err(Error::NvrBusy));
    assert!(!driver.is_synced(&screen));
    assert_eq!(
        driver.flush_next(&screen).await.unwrap(),
        FlushState::NoChange
    );
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_reinit_if_stalled_restores_pending_vm0_without_false_stall() {
    use core::future::Future;
    use core::future::pending;
    use core::pin::pin;
    use core::task::Context;
    use core::task::Waker;

    struct PauseWhileBusy;
    impl AsyncDelayNs for PauseWhileBusy {
        async fn delay_ns(&mut self, ns: u32) {
            if ns == 1_000_000 {
                pending::<()>().await;
            }
        }
    }

    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let pixels = [0x55; GLYPH_BYTES];
    let glyphs = [pixels, [0xAA; GLYPH_BYTES]];
    push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
    push_glyph_program(&mut expectations, vm0, 1, 0x40, &pixels);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    // reinit_if_stalled observes VM0 with OSD disabled (not a hardware stall).
    push_end_string(&mut expectations);
    push_read(
        &mut expectations,
        registers::VM0,
        registers::VM0_VIDEO_MODE_PAL,
    );
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);

    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, test_config())
        .await
        .unwrap();
    let screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    let mut delay = PauseWhileBusy;
    {
        let mut upload = pin!(driver.write_glyphs(&mut delay, 257, &glyphs));
        let mut context = Context::from_waker(Waker::noop());
        assert!(upload.as_mut().poll(&mut context).is_pending());
    }

    assert!(!driver.reinit_if_stalled(&mut AsyncNoopDelay).await.unwrap());
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_clear_display_waits_for_hardware_before_returning() {
    let dmm = registers::DMM_INVERT_PIXEL_COLOR;
    let clear = dmm | registers::DMM_CLEAR_DISPLAY;
    let mut expectations = init_success_expectations(0);
    push_write(&mut expectations, registers::DMM, dmm);
    push_write(&mut expectations, registers::DMM, clear);
    push_read(&mut expectations, registers::DMM, clear);
    push_read(&mut expectations, registers::DMM, dmm);
    push_display_byte(&mut expectations, 0, b'A');

    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, test_config())
        .await
        .unwrap();
    driver.set_invert(true).await.unwrap();
    driver.clear_display().await.unwrap();
    driver.write_char(0, 0, b'A').await.unwrap();
    driver.release().done();
}

#[test]
fn test_display_write_waits_after_clear_display_timeout() {
    let clear = registers::DMM_CLEAR_DISPLAY;
    let mut expectations = init_success_expectations(0);
    push_write(&mut expectations, registers::DMM, clear);
    for _ in 0..DISPLAY_CLEAR_POLL_TRIES {
        push_read(&mut expectations, registers::DMM, clear);
    }
    push_read(&mut expectations, registers::DMM, clear);
    push_read(&mut expectations, registers::DMM, 0);
    push_display_run(&mut expectations, 0, b"AB");

    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, test_config())
        .unwrap();
    assert_eq!(driver.clear_display(), Err(Error::DisplayClearTimeout));
    driver.write_text(0, 0, b"AB").unwrap();
    driver.release().done();
}

#[test]
fn test_glyph_upload_display_clear_timeout() {
    let mut expectations = init_success_expectations(0);
    for _ in 0..GLYPH_NVR_POLL_TRIES {
        push_read(
            &mut expectations,
            registers::DMM,
            registers::DMM_CLEAR_DISPLAY,
        );
    }
    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, test_config())
        .unwrap();
    let pixels = [0_u8; GLYPH_BYTES];
    assert_eq!(
        driver.write_glyph(&mut NoopDelay, 0, &pixels),
        Err(Error::DisplayClearTimeout)
    );
    driver.release().done();
}

#[test]
fn test_glyph_batch_spi_error_restores_vm0() {
    #[derive(Debug)]
    struct FailCmdiWrite {
        spi: SpiMock<u8>,
        fail_next: bool,
    }

    impl embedded_hal::spi::ErrorType for FailCmdiWrite {
        type Error = embedded_hal::spi::ErrorKind;
    }

    impl BlockingSpiDevice for FailCmdiWrite {
        fn transaction(
            &mut self,
            operations: &mut [BlockingOperation<'_, u8>],
        ) -> Result<(), Self::Error> {
            if self.fail_next
                && matches!(
                    operations,
                    [BlockingOperation::Write([registers::CMDI, 0xAA])]
                )
            {
                self.fail_next = false;
                return Err(embedded_hal::spi::ErrorKind::Other);
            }
            BlockingSpiDevice::transaction(&mut self.spi, operations)
        }
    }

    let mut expectations = init_success_expectations(0);
    let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
    let first = [0x55; GLYPH_BYTES];
    let second = [0xAA; GLYPH_BYTES];
    push_glyph_program(&mut expectations, vm0, 0, 0, &first);
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::CMAH, 1);
    push_write(&mut expectations, registers::CMAL, 0);
    // CMDI write fails here; finish_glyph_write must still poll STAT and restore VM0.
    push_read(&mut expectations, registers::STAT, 0);
    push_write(&mut expectations, registers::VM0, vm0);

    let spi = FailCmdiWrite {
        spi: SpiMock::new(&expectations),
        fail_next: true,
    };
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, test_config())
        .unwrap();
    assert_eq!(
        driver.write_glyphs(&mut NoopDelay, 0, &[first, second]),
        Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
    );
    driver.release().spi.done();
}

#[test]
fn test_init_auto_video_detects_ntsc_geometry() {
    let config = Config {
        video_mode: VideoMode::Auto,
        ..Config::default()
    };
    let expectations =
        init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, Some(0));
    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let driver = driver.init(&mut delay, config).unwrap();
    let state = driver.state();
    assert_eq!(state.video_mode, VideoMode::Ntsc);
    assert_eq!(state.geometry.rows(), 13);
    assert_eq!(state.geometry.len(), 390);
    let mut spi = driver.release();
    spi.done();
}

#[futures_test::test]
async fn test_video_mode_follows_hot_plug_and_respects_fixed_mode() {
    let config = Config::auto();
    let mut expectations =
        init_success_expectations_with_config(0, config, Some(registers::STAT_LOS));
    let enabled = registers::VM0_OSD_ENABLE;
    let pal = registers::VM0_VIDEO_MODE_PAL | enabled;

    push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
    push_read(&mut expectations, registers::STAT, registers::STAT_NTSC);
    push_write(&mut expectations, registers::VM0, enabled);
    push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
    push_write(&mut expectations, registers::VM0, pal);
    push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
    push_read(&mut expectations, registers::STAT, registers::STAT_NTSC);
    push_write(&mut expectations, registers::VM0, enabled);

    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut screen = driver.screen();
    assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
    assert_eq!(
        driver.refresh_video_mode().await.unwrap(),
        Some(VideoMode::Ntsc)
    );
    assert_eq!(driver.geometry().rows(), 13);
    assert_eq!(
        driver.flush_chunk(&screen, 0).await,
        Err(Error::Screen(ScreenError::geometry_mismatch(
            driver.geometry(),
            screen.geometry()
        )))
    );
    screen.resize(driver.geometry());
    assert_eq!(
        driver.flush_chunk(&screen, 0).await.unwrap(),
        FlushState::Partial
    );
    assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
    assert_eq!(driver.state().video_mode, VideoMode::Ntsc);

    assert_eq!(
        driver.set_video_mode(VideoMode::Pal).await.unwrap(),
        Some(VideoMode::Pal)
    );
    assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
    assert_eq!(driver.set_video_mode(VideoMode::Auto).await.unwrap(), None);
    assert_eq!(
        driver.refresh_video_mode().await.unwrap(),
        Some(VideoMode::Ntsc)
    );
    driver.release().done();
}

#[test]
fn test_stall_recovery_reapplies_runtime_settings_and_forces_redraw() {
    let config = test_config();
    let mut expectations = init_success_expectations(0);
    let frame = [b' '; MAX_SCREEN_CELLS as usize];
    push_display_run(&mut expectations, 0, &frame);
    for register in registers::RB0..=registers::RB15 {
        push_write(&mut expectations, register, 4);
    }
    push_write(&mut expectations, registers::HOS, 29);
    push_write(&mut expectations, registers::VOS, 18);
    push_write(&mut expectations, registers::VM1, 0xe7);
    push_write(
        &mut expectations,
        registers::VM0,
        registers::VM0_VIDEO_MODE_PAL,
    );
    push_end_string(&mut expectations);
    push_read(
        &mut expectations,
        registers::VM0,
        registers::VM0_VIDEO_MODE_PAL,
    );
    push_end_string(&mut expectations);
    push_read(&mut expectations, registers::VM0, registers::VM0_RESET);
    push_read(&mut expectations, registers::VM0, registers::VM0_RESET);
    push_read(&mut expectations, registers::VM0, 0);
    push_read(&mut expectations, registers::OSDM, registers::OSDM_DEFAULT);
    push_read(
        &mut expectations,
        registers::DMM,
        registers::DMM_CLEAR_DISPLAY,
    );
    push_read(&mut expectations, registers::DMM, 0);
    push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    push_read(&mut expectations, registers::STAT, 0);

    let current = Config {
        black_level: 1,
        white_level: 3,
        h_offset: 3,
        v_offset: -2,
        background_mode: BackgroundMode::Gray,
        background_gray: 6,
        osd_enabled: false,
        ..config
    };
    push_config_registers(&mut expectations, current, VideoMode::Pal);
    push_display_run(&mut expectations, 0, &frame);

    let mut delay = NoopDelay;
    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut delay, config)
        .unwrap();
    let screen = driver.screen();
    driver.flush(&screen).unwrap();
    assert!(matches!(driver.set_brightness(4, 0), Err(Error::Config(_))));
    assert!(matches!(driver.set_offsets(0, 16), Err(Error::Config(_))));
    assert!(matches!(
        driver.set_background(BackgroundMode::Gray, 8),
        Err(Error::Config(_))
    ));
    driver.set_brightness(1, 3).unwrap();
    driver.set_offsets(3, -2).unwrap();
    driver.set_background(BackgroundMode::Gray, 6).unwrap();
    driver.set_osd_enabled(false).unwrap();
    assert!(!driver.reinit_if_stalled(&mut delay).unwrap());
    assert!(driver.is_synced(&screen));
    assert!(driver.reinit_if_stalled(&mut delay).unwrap());
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_stall_checks_offsets_when_vm0_and_brightness_match_reset_defaults() {
    let config = Config::ntsc()
        .with_osd_enabled(false)
        .with_offsets(3, -2)
        .unwrap();
    let mut expectations = init_success_expectations_with_config(0, config, None);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_AUTO_INCREMENT,
    );
    push_end_string(&mut expectations);
    push_read(&mut expectations, registers::VM0, 0x80);
    push_read(&mut expectations, registers::RB0, 0x01);
    push_read(&mut expectations, registers::VM1, 0x47);
    push_read(&mut expectations, registers::DMM, 0);
    push_read(&mut expectations, registers::HOS, 29);
    push_read(&mut expectations, registers::VOS, 18);

    push_end_string(&mut expectations);
    push_read(&mut expectations, registers::VM0, 0x80);
    push_read(&mut expectations, registers::RB0, 0x01);
    push_read(&mut expectations, registers::VM1, 0x47);
    push_read(&mut expectations, registers::DMM, 0);
    push_read(&mut expectations, registers::HOS, 32);
    push_read(&mut expectations, registers::VM0, 0);
    push_read(&mut expectations, registers::OSDM, registers::OSDM_DEFAULT);
    push_read(&mut expectations, registers::DMM, 0);
    push_read(&mut expectations, registers::STAT, 0);
    push_config_registers(&mut expectations, config, VideoMode::Ntsc);

    let mut delay = NoopDelay;
    let mut blocking = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut delay, config)
        .unwrap();
    blocking
        .raw_write_register(registers::DMM, registers::DMM_AUTO_INCREMENT)
        .unwrap();
    assert!(!blocking.reinit_if_stalled(&mut delay).unwrap());
    assert!(blocking.reinit_if_stalled(&mut delay).unwrap());
    blocking.release().done();

    let mut delay = AsyncNoopDelay;
    let mut asynchronous = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut delay, config)
        .await
        .unwrap();
    asynchronous
        .raw_write_register(registers::DMM, registers::DMM_AUTO_INCREMENT)
        .await
        .unwrap();
    assert!(!asynchronous.reinit_if_stalled(&mut delay).await.unwrap());
    assert!(asynchronous.reinit_if_stalled(&mut delay).await.unwrap());
    asynchronous.release().done();
}

#[test]
fn test_flush_restores_partial_runtime_write_without_redrawing() {
    #[derive(Debug)]
    struct FailVerticalOffset(SpiMock<u8>);

    impl embedded_hal::spi::ErrorType for FailVerticalOffset {
        type Error = embedded_hal::spi::ErrorKind;
    }

    impl BlockingSpiDevice for FailVerticalOffset {
        fn transaction(
            &mut self,
            operations: &mut [BlockingOperation<'_, u8>],
        ) -> Result<(), Self::Error> {
            if matches!(operations, [BlockingOperation::Write([registers::VOS, 15])]) {
                return Err(embedded_hal::spi::ErrorKind::Other);
            }
            BlockingSpiDevice::transaction(&mut self.0, operations)
        }
    }

    let config = test_config();
    let mut expectations = init_success_expectations(0);
    push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
    push_write(&mut expectations, registers::HOS, 31);
    push_config_registers(&mut expectations, config, VideoMode::Pal);
    let mut driver = Max7456Blocking::new(FailVerticalOffset(SpiMock::new(&expectations)))
        .init(&mut NoopDelay, config)
        .unwrap();
    let screen = driver.screen();
    driver.flush(&screen).unwrap();

    assert_eq!(
        driver.set_offsets(1, 1),
        Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
    );
    assert_eq!(driver.flush_chunk(&screen, 0).unwrap(), FlushState::Partial);
    assert!(!driver.is_synced(&screen));
    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::NoChange);
    assert!(driver.is_synced(&screen));
    driver.release().0.done();
}

#[test]
fn test_init_not_found_blocking() {
    let expectations: &[SpiTransaction<u8>] = &[
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::END_STRING]),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
        SpiTransaction::read(0x00),
        SpiTransaction::transaction_end(),
    ];
    let spi = SpiMock::new(expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let init_err = driver.init(&mut delay, test_config()).err().unwrap();
    assert!(matches!(init_err.error, Error::NotFound { osdm: 0x00 }));
    let mut spi = init_err.driver.release();
    spi.done();
}

#[futures_test::test]
async fn test_init_not_found_async() {
    let expectations: &[SpiTransaction<u8>] = &[
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::END_STRING]),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
        SpiTransaction::read(0x00),
        SpiTransaction::transaction_end(),
    ];
    let spi = SpiMock::new(expectations);
    let driver = Max7456Async::new(spi);
    let mut delay = AsyncNoopDelay;
    let init_err = driver.init(&mut delay, test_config()).await.err().unwrap();
    assert!(matches!(init_err.error, Error::NotFound { osdm: 0x00 }));
    let mut spi = init_err.driver.release();
    spi.done();
}

#[test]
fn test_init_nvr_busy_timeout_blocking() {
    let mut expectations = vec![
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::END_STRING]),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
        SpiTransaction::read(registers::OSDM_DEFAULT),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::VM0, 0]),
        SpiTransaction::transaction_end(),
    ];
    for _ in 0..NVR_BUSY_POLL_TRIES {
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
    }

    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let init_err = driver.init(&mut delay, test_config()).err().unwrap();
    assert!(matches!(init_err.error, Error::NvrBusyTimeout));
    let mut spi = init_err.driver.release();
    spi.done();
}

#[test]
fn test_display_byte_writes_address_and_sanitized_data() {
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_write(&mut expectations, registers::DMAH, 0x01);
    push_write(&mut expectations, registers::DMAL, 0xdf);
    push_write(&mut expectations, registers::DMDI, b' ');

    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let mut driver = driver.init(&mut delay, test_config()).unwrap();
    driver.write_char(29, 15, registers::END_STRING).unwrap();
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_display_run_uses_auto_increment_and_restores_dmm() {
    let config = Config {
        invert: true,
        ..test_config()
    };
    let mut expectations =
        init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_INVERT_PIXEL_COLOR | registers::DMM_AUTO_INCREMENT,
    );
    push_write(&mut expectations, registers::DMAH, 0x00);
    push_write(&mut expectations, registers::DMAL, 0x00);
    push_write(&mut expectations, registers::DMDI, b'A');
    push_write(&mut expectations, registers::DMDI, b' ');
    push_write(&mut expectations, registers::DMDI, b'C');
    expectations.push(SpiTransaction::transaction_start());
    expectations.push(SpiTransaction::write_vec(vec![registers::END_STRING]));
    expectations.push(SpiTransaction::transaction_end());
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_INVERT_PIXEL_COLOR,
    );

    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let mut driver = driver.init(&mut delay, config).unwrap();
    driver
        .write_text(0, 0, &[b'A', registers::END_STRING, b'C'])
        .unwrap();
    assert_eq!(driver.state().dmm, registers::DMM_INVERT_PIXEL_COLOR);
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_display_write_bounds_after_init() {
    let expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let spi = SpiMock::new(&expectations);
    let driver = Max7456Blocking::new(spi);
    let mut delay = NoopDelay;
    let mut driver = driver.init(&mut delay, test_config()).unwrap();
    let err = driver.write_char(30, 0, b'A').err().unwrap();
    assert_eq!(
        err,
        Error::Screen(ScreenError::invalid_coordinate(30, 0, 30, 16))
    );
    assert_eq!(
        driver.write_text(29, 0, b"AB"),
        Err(Error::Screen(ScreenError::out_of_bounds(29, 30)))
    );
    let oversized = vec![b'A'; usize::from(u16::MAX) + 1];
    assert_eq!(
        driver.write_text(0, 0, &oversized),
        Err(Error::Screen(ScreenError::input_too_long(
            oversized.len(),
            u16::MAX
        )))
    );
    let mut spi = driver.release();
    spi.done();
}

#[test]
fn test_flush_next_blocking_flushes_incrementally() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
    push_display_run(&mut expectations, 0, &spaces);
    push_display_run(&mut expectations, 0, b"AB");
    push_display_byte(&mut expectations, 10, b'X');

    let spi = SpiMock::new(&expectations);
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, config)
        .unwrap();
    let mut screen = driver.screen();
    driver.flush(&screen).unwrap();
    screen.write_bytes(0, 0, b"AB").unwrap();
    screen.write_byte(10, 0, b'X').unwrap();

    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Partial);
    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Complete);
    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::NoChange);
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[test]
fn test_batched_flush_next_writes_the_entire_dirty_run() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let screen = Screen::new(config.video_mode.geometry().unwrap());
    for (batch, values) in screen.as_slice().chunks(DISPLAY_BATCH_CELLS).enumerate() {
        push_batch(
            &mut expectations,
            (batch * DISPLAY_BATCH_CELLS) as u16,
            values,
            dmm_value(config),
        );
    }
    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, config)
        .unwrap();
    driver.set_display_write_batching(true);

    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Complete);
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[test]
fn test_flush_blocking_redraws_after_direct_write() {
    let config = Config {
        video_mode: VideoMode::Ntsc,
        ..test_config()
    };
    let mut expectations =
        init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
    let mut redraw = vec![b'A', 0];
    redraw.resize(config.video_mode.geometry().unwrap().len() as usize, b' ');
    push_display_run(&mut expectations, 0, &redraw);
    push_display_byte(&mut expectations, 0, b'Q');
    push_display_byte(&mut expectations, 0, b'A');

    let spi = SpiMock::new(&expectations);
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, config)
        .unwrap();
    let mut screen = Screen::new(VideoMode::Pal.geometry().unwrap());
    screen.write_bytes(0, 0, &[b'A', 0]).unwrap();
    let mismatch = Error::Screen(ScreenError::GeometryMismatch {
        expected: driver.geometry(),
        got: screen.geometry(),
    });
    assert!(!driver.is_synced(&screen));
    assert_eq!(driver.flush(&screen), Err(mismatch));
    assert_eq!(driver.flush_next(&screen), Err(mismatch));
    assert_eq!(driver.flush_chunk(&screen, 0), Err(mismatch));
    screen.resize(driver.geometry());
    driver.flush(&screen).unwrap();
    assert!(driver.is_synced(&screen));

    driver.write_char(0, 0, b'Q').unwrap();
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_flush_next_async_flushes_incrementally() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
    push_display_run(&mut expectations, 0, &spaces);
    push_display_run(&mut expectations, 0, b"AB");
    push_display_byte(&mut expectations, 10, b'X');

    let spi = SpiMock::new(&expectations);
    let mut driver = Max7456Async::new(spi)
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    screen.write_bytes(0, 0, b"AB").unwrap();
    screen.write_byte(10, 0, b'X').unwrap();

    assert_eq!(
        driver.flush_next(&screen).await.unwrap(),
        FlushState::Partial
    );
    assert_eq!(
        driver.flush_next(&screen).await.unwrap(),
        FlushState::Complete
    );
    assert_eq!(
        driver.flush_next(&screen).await.unwrap(),
        FlushState::NoChange
    );
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_flush_async_tracks_direct_runs_and_switches_screens() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let mut initial = vec![b'A', 0];
    initial.resize(config.video_mode.geometry().unwrap().len() as usize, b' ');
    push_display_run(&mut expectations, 0, &initial);
    push_display_run(&mut expectations, 0, b"Q ");
    push_display_run(&mut expectations, 0, &[b'A', 0]);
    push_display_run(&mut expectations, 0, b"Q ");

    let mut driver = Max7456Async::new(SpiMock::new(&expectations))
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut first = driver.screen();
    first.write_bytes(0, 0, &[b'A', 0]).unwrap();
    let mut second = driver.screen();
    second.write_byte(0, 0, b'Q').unwrap();

    driver.flush(&first).await.unwrap();
    assert!(driver.is_synced(&first));

    driver
        .write_text(0, 0, &[b'Q', registers::END_STRING])
        .await
        .unwrap();
    assert!(!driver.is_synced(&first));
    assert!(driver.is_synced(&second));
    driver.flush(&second).await.unwrap();

    driver.flush(&first).await.unwrap();
    assert!(driver.is_synced(&first));
    assert!(!driver.is_synced(&second));
    driver.flush(&second).await.unwrap();
    assert!(driver.is_synced(&second));
    driver.release().done();
}

#[test]
fn test_clear_and_raw_access_invalidate_display_contents() {
    let config = test_config();
    let mut expectations = init_success_expectations(0);
    let mut frame = [b' '; MAX_SCREEN_CELLS as usize];
    *frame.first_mut().unwrap() = 0;
    push_display_run(&mut expectations, 0, &frame);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_CLEAR_DISPLAY,
    );
    push_read(&mut expectations, registers::DMM, 0);
    push_display_run(&mut expectations, 0, &frame);
    push_write(&mut expectations, registers::DMDI, b'X');
    push_display_run(&mut expectations, 0, &frame);
    push_display_run(&mut expectations, 0, &frame);
    push_display_run(&mut expectations, 0, &frame);
    push_write(&mut expectations, registers::VM0, registers::VM0_RESET);

    let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
        .init(&mut NoopDelay, config)
        .unwrap();
    let mut screen = driver.screen();
    screen.write_byte(0, 0, 0).unwrap();

    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();
    assert!(driver.is_synced(&screen));

    driver.clear_display().unwrap();
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();

    driver.raw_write_register(registers::DMDI, b'X').unwrap();
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();

    driver.invalidate_display();
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();

    let _spi = driver.bus();
    assert!(!driver.is_synced(&screen));
    driver.flush(&screen).unwrap();

    driver
        .raw_write_register(registers::VM0, registers::VM0_RESET)
        .unwrap();
    assert!(!driver.is_synced(&screen));
    driver.release().done();
}

#[futures_test::test]
async fn test_flush_chunk_async_bounds_redraw_and_fragmented_runs() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let spaces = [b' '; 64];
    for start in (0..448).step_by(64) {
        push_display_run(&mut expectations, start, &spaces);
    }
    push_display_run(&mut expectations, 448, &[b' '; 32]);
    push_display_byte(&mut expectations, 0, b'A');
    push_display_byte(&mut expectations, 10, b'B');
    push_display_byte(&mut expectations, 11, b'C');

    let spi = SpiMock::new(&expectations);
    let mut driver = Max7456Async::new(spi)
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut screen = driver.screen();

    assert_eq!(
        driver.flush_chunk(&screen, 0).await.unwrap(),
        FlushState::Partial
    );
    for _ in 0..7 {
        assert_eq!(
            driver.flush_chunk(&screen, 64).await.unwrap(),
            FlushState::Partial
        );
    }
    assert_eq!(
        driver.flush_chunk(&screen, 64).await.unwrap(),
        FlushState::Complete
    );
    assert_eq!(
        driver.flush_chunk(&screen, 0).await.unwrap(),
        FlushState::NoChange
    );

    screen.write_byte(0, 0, b'A').unwrap();
    screen.write_bytes(10, 0, b"BC").unwrap();
    assert_eq!(
        driver.flush_chunk(&screen, 2).await.unwrap(),
        FlushState::Partial
    );
    assert_eq!(
        driver.flush_chunk(&screen, 2).await.unwrap(),
        FlushState::Complete
    );
    assert!(driver.is_synced(&screen));
    driver.release().done();
}

#[test]
fn test_flush_chunk_blocking_retries_only_uncommitted_cells() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
    push_display_run(&mut expectations, 0, &spaces);
    push_display_byte(&mut expectations, 0, b'A');
    push_display_address(&mut expectations, 10);
    push_display_byte(&mut expectations, 10, b' ');

    let spi = FailDisplayWrite {
        spi: SpiMock::new(&expectations),
        fail_next_x: true,
    };
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, config)
        .unwrap();
    let mut screen = driver.screen();
    driver.flush(&screen).unwrap();
    screen.write_byte(0, 0, b'A').unwrap();
    screen.write_byte(10, 0, b'X').unwrap();

    assert_eq!(
        driver.flush_chunk(&screen, 2),
        Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
    );
    // Even if drawing reverts the failed cell, its hardware contents are unknown.
    screen.write_byte(10, 0, b' ').unwrap();
    assert!(!driver.is_synced(&screen));
    assert_eq!(
        driver.flush_chunk(&screen, 2).unwrap(),
        FlushState::Complete
    );
    assert!(driver.is_synced(&screen));
    driver.release().spi.done();
}

#[derive(Debug)]
struct FailDisplayWrite {
    spi: SpiMock<u8>,
    fail_next_x: bool,
}

impl embedded_hal::spi::ErrorType for FailDisplayWrite {
    type Error = embedded_hal::spi::ErrorKind;
}

impl BlockingSpiDevice for FailDisplayWrite {
    fn transaction(
        &mut self,
        operations: &mut [BlockingOperation<'_, u8>],
    ) -> Result<(), Self::Error> {
        if self.fail_next_x
            && matches!(
                operations,
                [BlockingOperation::Write([registers::DMDI, b'X'])]
            )
        {
            self.fail_next_x = false;
            return Err(embedded_hal::spi::ErrorKind::Other);
        }
        BlockingSpiDevice::transaction(&mut self.spi, operations)
    }
}

#[test]
fn test_batched_flush_keeps_completed_batch_on_spi_error() {
    let config = Config {
        invert: true,
        ..test_config()
    };
    let dmm = registers::DMM_INVERT_PIXEL_COLOR;
    let mut expectations =
        init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
    let mut start = 0;
    while start < 480 {
        let cells = usize::from((480_u16 - start).min(DISPLAY_BATCH_CELLS as u16));
        push_batch(&mut expectations, start, &vec![b' '; cells], dmm);
        start += cells as u16;
    }
    push_batch(&mut expectations, 240, &[b'A'; DISPLAY_BATCH_CELLS], dmm);
    push_batch_setup(&mut expectations, 304, dmm);
    push_end_string(&mut expectations);
    push_write(&mut expectations, registers::DMM, dmm);
    push_batch(&mut expectations, 304, b"XY", dmm);

    let spi = InterruptBatch {
        spi: SpiMock::new(&expectations),
        interrupt: true,
    };
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, config)
        .unwrap();
    assert!(!driver.display_write_batching());
    driver.set_display_write_batching(true);
    assert!(driver.display_write_batching());
    let mut screen = driver.screen();
    driver.flush(&screen).unwrap();
    for row in 8..10 {
        screen.write_bytes(0, row, &[b'A'; 30]).unwrap();
    }
    screen.write_bytes(0, 10, b"AAAAXY").unwrap();

    assert_eq!(
        driver.flush_chunk(&screen, 66),
        Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
    );
    assert!(!driver.is_synced(&screen));
    assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Complete);
    assert!(driver.is_synced(&screen));
    driver.release().spi.done();
}

#[futures_test::test]
async fn test_batched_flush_recovers_after_cancellation() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::Context;
    use core::task::Waker;

    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_display_run(&mut expectations, 0, &[b' '; 480]);
    push_batch_setup(&mut expectations, 10, 0);
    push_end_string(&mut expectations);
    push_write(&mut expectations, registers::DMM, 0);
    push_read(&mut expectations, registers::STAT, 0);
    push_batch(&mut expectations, 10, b"XY", 0);
    // Direct writes also split and sanitize each payload, including the address high byte.
    push_batch(&mut expectations, 255, &[b' '; DISPLAY_BATCH_CELLS], 0);
    push_display_byte(&mut expectations, 319, b'Z');

    let spi = InterruptBatch {
        spi: SpiMock::new(&expectations),
        interrupt: true,
    };
    let mut driver = Max7456Async::new(spi)
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    driver.set_display_write_batching(true);
    screen.write_bytes(10, 0, b"XY").unwrap();

    {
        let mut flush = pin!(driver.flush_chunk(&screen, 64));
        let mut context = Context::from_waker(Waker::noop());
        assert!(flush.as_mut().poll(&mut context).is_pending());
    }

    assert!(!driver.is_synced(&screen));
    driver.read_status().await.unwrap();
    assert_eq!(
        driver.flush_chunk(&screen, 64).await.unwrap(),
        FlushState::Complete
    );
    let mut values = vec![registers::END_STRING; DISPLAY_BATCH_CELLS];
    values.push(b'Z');
    let position = DisplayPosition::from_index(255);
    driver
        .write_display_run_at(position, &values)
        .await
        .unwrap();
    driver.release().spi.done();
}

#[test]
fn test_default_display_run_recovers_after_spi_error() {
    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_AUTO_INCREMENT,
    );
    push_display_address(&mut expectations, 10);
    push_write(&mut expectations, registers::DMDI, b'A');
    push_end_string(&mut expectations);
    push_write(&mut expectations, registers::DMM, 0);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_INVERT_PIXEL_COLOR,
    );
    push_display_byte(&mut expectations, 10, b'Q');

    let spi = FailDisplayWrite {
        spi: SpiMock::new(&expectations),
        fail_next_x: true,
    };
    let mut driver = Max7456Blocking::new(spi)
        .init(&mut NoopDelay, config)
        .unwrap();
    assert_eq!(
        driver.write_text(10, 0, b"AX"),
        Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
    );
    driver.set_invert(true).unwrap();
    assert_eq!(driver.state().dmm, registers::DMM_INVERT_PIXEL_COLOR);
    driver.write_char(10, 0, b'Q').unwrap();
    driver.release().spi.done();
}

#[futures_test::test]
async fn test_default_flush_recovers_after_cancellation() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::Context;
    use core::task::Waker;

    let config = test_config();
    let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
    push_display_run(&mut expectations, 0, &[b' '; 480]);
    push_write(
        &mut expectations,
        registers::DMM,
        registers::DMM_AUTO_INCREMENT,
    );
    push_display_address(&mut expectations, 10);
    push_write(&mut expectations, registers::DMDI, b'A');
    push_end_string(&mut expectations);
    push_write(&mut expectations, registers::DMM, 0);
    push_display_run(&mut expectations, 10, b"  ");

    let spi = InterruptBatch {
        spi: SpiMock::new(&expectations),
        interrupt: true,
    };
    let mut driver = Max7456Async::new(spi)
        .init(&mut AsyncNoopDelay, config)
        .await
        .unwrap();
    let mut screen = driver.screen();
    driver.flush(&screen).await.unwrap();
    screen.write_bytes(10, 0, b"AX").unwrap();

    {
        let mut flush = pin!(driver.flush_next(&screen));
        let mut context = Context::from_waker(Waker::noop());
        assert!(flush.as_mut().poll(&mut context).is_pending());
    }

    // The first byte reached the chip. Requesting the original frame still needs a write.
    screen.write_bytes(10, 0, b"  ").unwrap();
    assert!(!driver.is_synced(&screen));
    assert_eq!(
        driver.flush_next(&screen).await.unwrap(),
        FlushState::Complete
    );
    assert!(driver.is_synced(&screen));
    driver.release().spi.done();
}

#[derive(Debug)]
struct InterruptBatch {
    spi: SpiMock<u8>,
    interrupt: bool,
}

impl embedded_hal::spi::ErrorType for InterruptBatch {
    type Error = embedded_hal::spi::ErrorKind;
}

impl BlockingSpiDevice for InterruptBatch {
    fn transaction(
        &mut self,
        operations: &mut [BlockingOperation<'_, u8>],
    ) -> Result<(), Self::Error> {
        if self.interrupt
            && matches!(
                operations,
                [BlockingOperation::Write([
                    b'X',
                    b'Y',
                    registers::END_STRING
                ])]
            )
        {
            self.interrupt = false;
            return Err(embedded_hal::spi::ErrorKind::Other);
        }
        BlockingSpiDevice::transaction(&mut self.spi, operations)
    }
}

impl AsyncSpiDevice for InterruptBatch {
    async fn transaction(
        &mut self,
        operations: &mut [AsyncOperation<'_, u8>],
    ) -> Result<(), Self::Error> {
        if self.interrupt
            && matches!(
                operations,
                [AsyncOperation::Write([b'X', b'Y', registers::END_STRING])]
                    | [AsyncOperation::Write([registers::DMDI, b'X'])]
            )
        {
            self.interrupt = false;
            core::future::pending::<()>().await;
        }
        AsyncSpiDevice::transaction(&mut self.spi, operations).await
    }
}

fn push_batch_setup(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, dmm: u8) {
    push_display_address(expectations, index);
    push_write(
        expectations,
        registers::DMM,
        dmm | registers::DMM_AUTO_INCREMENT,
    );
}

fn push_batch(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, values: &[u8], dmm: u8) {
    push_batch_setup(expectations, index, dmm);
    let mut payload = values.to_vec();
    payload.push(registers::END_STRING);
    expectations.extend([
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(payload),
        SpiTransaction::transaction_end(),
    ]);
    push_write(expectations, registers::DMM, dmm);
}

fn push_end_string(expectations: &mut Vec<SpiTransaction<u8>>) {
    expectations.extend([
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::END_STRING]),
        SpiTransaction::transaction_end(),
    ]);
}

fn push_glyph_program(
    expectations: &mut Vec<SpiTransaction<u8>>,
    vm0: u8,
    character: u8,
    bank: u8,
    pixels: &[u8; GLYPH_BYTES],
) {
    push_read(expectations, registers::DMM, 0);
    push_read(expectations, registers::STAT, 0);
    push_read(expectations, registers::VM0, vm0);
    push_write(
        expectations,
        registers::VM0,
        vm0 & !registers::VM0_OSD_ENABLE,
    );
    push_read(expectations, registers::STAT, 0);
    push_glyph_data(expectations, character, bank, pixels);
}

fn push_glyph_data(
    expectations: &mut Vec<SpiTransaction<u8>>,
    character: u8,
    bank: u8,
    pixels: &[u8; GLYPH_BYTES],
) {
    push_write(expectations, registers::CMAH, character);
    for (offset, value) in pixels.iter().copied().enumerate() {
        push_write(expectations, registers::CMAL, bank | offset as u8);
        push_write(expectations, registers::CMDI, value);
    }
    push_write(expectations, registers::CMM, 0xa0);
}

fn push_display_run(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, values: &[u8]) {
    push_write(expectations, registers::DMM, registers::DMM_AUTO_INCREMENT);
    push_display_address(expectations, index);
    for value in values {
        push_write(expectations, registers::DMDI, *value);
    }
    push_end_string(expectations);
    push_write(expectations, registers::DMM, 0);
}

fn push_display_byte(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, value: u8) {
    push_display_address(expectations, index);
    push_write(expectations, registers::DMDI, value);
}

fn push_display_address(expectations: &mut Vec<SpiTransaction<u8>>, index: u16) {
    let [high, low] = index.to_be_bytes();
    push_write(expectations, registers::DMAH, high);
    push_write(expectations, registers::DMAL, low);
}

fn test_config() -> Config {
    Config {
        video_mode: VideoMode::Pal,
        ..Config::default()
    }
}

fn push_write(expectations: &mut Vec<SpiTransaction<u8>>, register: u8, value: u8) {
    expectations.push(SpiTransaction::transaction_start());
    expectations.push(SpiTransaction::write_vec(vec![register, value]));
    expectations.push(SpiTransaction::transaction_end());
}

fn push_read(expectations: &mut Vec<SpiTransaction<u8>>, register: u8, value: u8) {
    expectations.push(SpiTransaction::transaction_start());
    expectations.push(SpiTransaction::write_vec(vec![register | registers::READ]));
    expectations.push(SpiTransaction::read(value));
    expectations.push(SpiTransaction::transaction_end());
}

fn init_success_expectations(cmal_readback: u8) -> Vec<SpiTransaction<u8>> {
    init_success_expectations_with_config(cmal_readback, test_config(), None)
}

fn init_success_expectations_with_config(
    cmal_readback: u8,
    config: Config,
    auto_video_stat: Option<u8>,
) -> Vec<SpiTransaction<u8>> {
    let mut expectations: Vec<SpiTransaction<u8>> = vec![
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::END_STRING]),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
        SpiTransaction::read(0x1b),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::VM0, 0]),
        SpiTransaction::transaction_end(),
    ];

    push_read(&mut expectations, registers::STAT, 0x00);
    let detect_tries = if (cmal_readback & registers::CMAL_CA8_BIT) != 0 {
        1
    } else {
        3
    };
    for _ in 0..detect_tries {
        push_write(&mut expectations, registers::CMAL, registers::CMAL_CA8_BIT);
        push_read(&mut expectations, registers::CMAL, cmal_readback);
    }

    expectations.extend([
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::VM0, registers::VM0_RESET]),
        SpiTransaction::transaction_end(),
        SpiTransaction::transaction_start(),
        SpiTransaction::write_vec(vec![registers::VM0 | registers::READ]),
        SpiTransaction::read(0x00),
        SpiTransaction::transaction_end(),
    ]);

    if let Some(stat) = auto_video_stat {
        push_read(&mut expectations, registers::STAT, stat);
    }

    let resolved_mode = if let Some(stat) = auto_video_stat {
        detected_video_mode(Status::from_raw(stat)).unwrap_or(VideoMode::Pal)
    } else {
        config.video_mode
    };
    push_config_registers(&mut expectations, config, resolved_mode);
    expectations
}

fn push_config_registers(
    expectations: &mut Vec<SpiTransaction<u8>>,
    config: Config,
    resolved_mode: VideoMode,
) {
    push_write(
        expectations,
        registers::VM0,
        vm0_value(config, resolved_mode),
    );
    for (register, value) in offset_writes(config) {
        push_write(expectations, register, value);
    }
    push_write(expectations, registers::VM1, vm1_value(config));
    push_write(expectations, registers::DMM, dmm_value(config));

    for register in registers::RB0..=registers::RB15 {
        let rb = brightness_register(config.black_level, config.white_level);
        push_write(expectations, register, rb);
    }
}
