use core::fmt;
use core::ops::Range;

use super::Configured;
use super::DISPLAY_BATCH_CELLS;
use super::DisplayPosition;
use super::RuntimeState;
use super::Status;
use super::encoding::ConfigRegisters;
use super::encoding::brightness_register;
use super::encoding::brightness_writes;
use super::encoding::detected_video_mode;
use super::encoding::dmm_value;
use super::encoding::offset_writes;
use super::encoding::runtime_state_from_config;
use super::encoding::vm0_value;
use super::encoding::vm1_value;
use crate::config::BackgroundMode;
use crate::config::Config;
use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::config::VideoMode;
use crate::error::ConfigError;
use crate::error::ScreenError;
use crate::registers;
use crate::registers::sanitize_display_byte;
use crate::screen::FlushState;
use crate::screen::Screen;

// Display writes sanitize END_STRING, so it can mark a cell with unknown contents.
const UNSYNCED: u8 = registers::END_STRING;

pub(super) struct DisplayRun<'a> {
    pub(super) position: DisplayPosition,
    pub(super) values: &'a [u8],
}

pub(super) struct RuntimeUpdate<W> {
    pub(super) writes: W,
    pub(super) config: Config,
    pub(super) runtime: RuntimeState,
}

type SingleRegisterUpdate = RuntimeUpdate<[(u8, u8); 1]>;

#[derive(Debug, Default)]
pub(super) struct Recovery {
    pub(super) dmm_restore: Option<u8>,
    pub(super) vm0_restore: Option<u8>,
    pub(super) config_restore: Option<ConfigRegisters>,
    pub(super) display_clear_pending: bool,
    // Raw access is available in every typestate. Apply this to the configured
    // shadow the next time it is used for a display write.
    shadow_invalidated: bool,
}

impl Recovery {
    pub(super) fn has_pending_restore(&self) -> bool {
        self.dmm_restore.is_some() || self.vm0_restore.is_some() || self.config_restore.is_some()
    }

    pub(super) fn invalidate_shadow(&mut self) {
        self.shadow_invalidated = true;
    }

    pub(super) fn record_raw_write(&mut self, register: u8, value: u8) {
        // A failed or cancelled SPI write may still have started the clear.
        let started_clear = register == registers::DMM && value & registers::DMM_CLEAR_DISPLAY != 0;
        self.display_clear_pending |= started_clear;
        if started_clear
            || register == registers::DMDI
            || (register == registers::VM0 && value & registers::VM0_RESET != 0)
        {
            self.invalidate_shadow();
        }
    }

    pub(super) fn display_clear_complete(&mut self, dmm: u8) -> bool {
        self.display_clear_pending = dmm & registers::DMM_CLEAR_DISPLAY != 0;
        !self.display_clear_pending
    }
}

impl fmt::Debug for Configured {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Configured")
            .field("runtime", &self.runtime)
            .field("batch_display_writes", &self.batch_display_writes)
            .field("scan_pos", &self.scan_pos)
            .finish_non_exhaustive()
    }
}

impl Configured {
    pub(super) fn new(config: Config, runtime: RuntimeState) -> Self {
        Self {
            config,
            runtime,
            batch_display_writes: false,
            shadow: [UNSYNCED; MAX_SCREEN_CELLS as usize],
            scan_pos: 0,
        }
    }

    pub(super) fn config_registers(&self) -> ConfigRegisters {
        ConfigRegisters::new(self.config, self.runtime)
    }

    pub(super) fn plan_video_mode(
        &self,
        requested: VideoMode,
        status: Option<Status>,
    ) -> Result<Option<SingleRegisterUpdate>, ConfigError> {
        let active = self.runtime.video_mode;
        let resolved = match requested {
            VideoMode::Auto => status.and_then(detected_video_mode).unwrap_or(active),
            mode => mode,
        };
        if resolved == active {
            return Ok(None);
        }

        let config = Config {
            video_mode: requested,
            ..self.config
        };
        let runtime = runtime_state_from_config(self.runtime.device_type, config, resolved)?;
        Ok(Some(RuntimeUpdate {
            writes: [(registers::VM0, runtime.vm0)],
            config,
            runtime,
        }))
    }

    pub(super) fn plan_brightness(
        &self,
        black: u8,
        white: u8,
    ) -> Result<RuntimeUpdate<impl Iterator<Item = (u8, u8)> + use<>>, ConfigError> {
        let config = self.config.with_brightness(black, white)?;
        Ok(RuntimeUpdate {
            writes: brightness_writes(brightness_register(black, white)),
            config,
            runtime: self.runtime,
        })
    }

    pub(super) fn plan_offsets(
        &self,
        horizontal: i8,
        vertical: i8,
    ) -> Result<RuntimeUpdate<[(u8, u8); 2]>, ConfigError> {
        let config = self.config.with_offsets(horizontal, vertical)?;
        Ok(RuntimeUpdate {
            writes: offset_writes(config),
            config,
            runtime: self.runtime,
        })
    }

    pub(super) fn plan_background(
        &self,
        mode: BackgroundMode,
        gray: u8,
    ) -> Result<SingleRegisterUpdate, ConfigError> {
        let config = Config {
            background_mode: mode,
            ..self.config.with_gray_background(gray)?
        };
        let vm1 = vm1_value(config);
        Ok(RuntimeUpdate {
            writes: [(registers::VM1, vm1)],
            config,
            runtime: RuntimeState {
                vm1,
                ..self.runtime
            },
        })
    }

    pub(super) fn plan_osd_enabled(&self, enabled: bool) -> SingleRegisterUpdate {
        let config = self.config.with_osd_enabled(enabled);
        let vm0 = vm0_value(config, self.runtime.video_mode);
        RuntimeUpdate {
            writes: [(registers::VM0, vm0)],
            config,
            runtime: RuntimeState {
                vm0,
                ..self.runtime
            },
        }
    }

    pub(super) fn plan_invert(&self, invert: bool) -> SingleRegisterUpdate {
        let config = self.config.with_invert(invert);
        let dmm = dmm_value(config);
        RuntimeUpdate {
            writes: [(registers::DMM, dmm)],
            config,
            runtime: RuntimeState {
                dmm,
                ..self.runtime
            },
        }
    }

    pub(super) fn commit_runtime_settings(
        &mut self,
        config: Config,
        runtime: RuntimeState,
        recovery: &mut Recovery,
    ) {
        if self.runtime.video_mode != runtime.video_mode || self.runtime.dmm != runtime.dmm {
            self.invalidate_display(recovery);
        }
        self.config = config;
        self.runtime = runtime;
    }

    pub(super) fn check_geometry(&self, screen: &Screen) -> Result<(), ScreenError> {
        let expected = self.runtime.geometry;
        let got = screen.geometry();
        if expected != got {
            return Err(ScreenError::geometry_mismatch(expected, got));
        }
        Ok(())
    }

    pub(super) fn invalidate_display(&mut self, recovery: &mut Recovery) {
        self.shadow.fill(UNSYNCED);
        self.scan_pos = 0;
        recovery.shadow_invalidated = false;
    }

    pub(super) fn apply_shadow_invalidation(&mut self, recovery: &mut Recovery) {
        if recovery.shadow_invalidated {
            self.invalidate_display(recovery);
        }
    }

    pub(super) fn is_synced(&self, screen: &Screen, recovery: &Recovery) -> bool {
        !recovery.has_pending_restore()
            && !recovery.shadow_invalidated
            && self.shadow_matches(screen)
    }

    fn shadow_matches(&self, screen: &Screen) -> bool {
        self.runtime.geometry == screen.geometry()
            && self.shadow.get(..screen.as_slice().len()) == Some(screen.as_slice())
    }

    pub(super) fn flush_status(
        &self,
        screen: &Screen,
        recovery: &Recovery,
    ) -> Result<FlushState, ScreenError> {
        self.check_geometry(screen)?;
        if self.is_synced(screen, recovery) {
            Ok(FlushState::NoChange)
        } else {
            Ok(FlushState::Partial)
        }
    }

    pub(super) fn next_dirty_run<'a>(&mut self, screen: &'a Screen) -> Option<DisplayRun<'a>> {
        self.plan_dirty_run(screen, usize::MAX)
    }

    pub(super) fn next_chunk_run<'a>(
        &mut self,
        screen: &'a Screen,
        remaining: usize,
    ) -> Option<DisplayRun<'a>> {
        let limit = if self.batch_display_writes {
            remaining.min(DISPLAY_BATCH_CELLS)
        } else {
            remaining
        };
        self.plan_dirty_run(screen, limit)
    }

    fn plan_dirty_run<'a>(&mut self, screen: &'a Screen, limit: usize) -> Option<DisplayRun<'a>> {
        let scan_pos = self.scan_pos;
        let cells = screen.as_slice().iter().zip(&self.shadow).enumerate();
        let Some((start, _)) = cells
            .clone()
            .skip(scan_pos)
            .chain(cells.take(scan_pos))
            .find(|(_, (desired, written))| desired != written)
        else {
            self.scan_pos = 0;
            return None;
        };
        let desired = screen.as_slice().get(start..)?;
        let len = desired
            .iter()
            .zip(self.shadow.get(start..)?)
            .take(limit)
            .take_while(|(desired, written)| desired != written)
            .count();
        Some(DisplayRun {
            position: DisplayPosition::from_index(u16::try_from(start).ok()?),
            values: desired.get(..len)?,
        })
    }

    pub(super) fn finish_run(&mut self, screen: &Screen, run: DisplayRun<'_>) -> FlushState {
        if self.shadow_matches(screen) {
            self.scan_pos = 0;
            FlushState::Complete
        } else {
            let end = usize::from(run.position.index()).saturating_add(run.values.len());
            self.scan_pos = if end == screen.as_slice().len() {
                0
            } else {
                end
            };
            FlushState::Partial
        }
    }

    fn shadow_range_mut(
        &mut self,
        position: DisplayPosition,
        len: usize,
    ) -> Result<&mut [u8], ScreenError> {
        let start = usize::from(position.index());
        let out_of_bounds =
            ScreenError::out_of_bounds(position.index(), self.runtime.geometry.len());
        let end = start.checked_add(len).ok_or(out_of_bounds)?;
        self.shadow.get_mut(start..end).ok_or(out_of_bounds)
    }

    pub(super) fn begin_display_write(
        &mut self,
        recovery: &mut Recovery,
        position: DisplayPosition,
        len: usize,
    ) -> Result<(), ScreenError> {
        self.apply_shadow_invalidation(recovery);
        // The hardware may receive some or all of the data if this write is interrupted.
        self.shadow_range_mut(position, len)?.fill(UNSYNCED);
        Ok(())
    }

    pub(super) fn commit_display_write(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), ScreenError> {
        for (cell, value) in self
            .shadow_range_mut(position, values.len())?
            .iter_mut()
            .zip(values)
        {
            *cell = sanitize_display_byte(*value);
        }
        Ok(())
    }
}

pub(super) fn write_text_position(
    geometry: ScreenGeometry,
    x: u8,
    y: u8,
    values: &[u8],
) -> Result<DisplayPosition, ScreenError> {
    let position = display_position(geometry, x, y)?;
    let len = display_slice_len(values)?;
    let row_end = geometry.row_end(y);
    let Some(end) = position.index().checked_add(len) else {
        return Err(ScreenError::out_of_bounds(position.index(), row_end));
    };
    if end > row_end {
        return Err(ScreenError::out_of_bounds(position.index(), row_end));
    }
    Ok(position)
}

pub(super) fn display_range(
    geometry: ScreenGeometry,
    position: u16,
    len: u16,
) -> Result<Range<u16>, ScreenError> {
    let Some(end) = position.checked_add(len) else {
        return Err(ScreenError::out_of_bounds(position, geometry.len()));
    };
    if end > geometry.len() {
        return Err(ScreenError::out_of_bounds(position, geometry.len()));
    }
    Ok(position..end)
}

pub(super) fn display_slice_len(values: &[u8]) -> Result<u16, ScreenError> {
    u16::try_from(values.len()).map_err(|_err| ScreenError::input_too_long(values.len(), u16::MAX))
}

pub(super) fn display_position(
    geometry: ScreenGeometry,
    x: u8,
    y: u8,
) -> Result<DisplayPosition, ScreenError> {
    geometry
        .index(x, y)
        .map(DisplayPosition::from_index)
        .ok_or_else(|| ScreenError::invalid_coordinate(x, y, geometry.columns(), geometry.rows()))
}
