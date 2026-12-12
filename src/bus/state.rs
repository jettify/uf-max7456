use core::fmt;

use super::Configured;
use super::DisplayPosition;
use super::RuntimeState;
use super::encoding::ConfigRegisters;
use crate::config::Config;
use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::error::ScreenError;
use crate::registers::sanitize_display_byte;
use crate::registers::{self};
use crate::screen::FlushState;
use crate::screen::Screen;

// Display writes sanitize END_STRING, so it can mark a cell with unknown contents.
const UNSYNCED: u8 = registers::END_STRING;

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
    pub(super) fn invalidate_shadow(&mut self) {
        self.shadow_invalidated = true;
    }

    pub(super) fn record_raw_write(&mut self, register: u8, value: u8) {
        // A failed or cancelled SPI write may still have started the clear.
        self.display_clear_pending =
            register == registers::DMM && value & registers::DMM_CLEAR_DISPLAY != 0;
        if self.display_clear_pending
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
        recovery.config_restore.is_none()
            && !recovery.shadow_invalidated
            && self.shadow_matches(screen)
    }

    fn shadow_matches(&self, screen: &Screen) -> bool {
        self.runtime.geometry == screen.geometry()
            && self.shadow.get(..screen.as_slice().len()) == Some(screen.as_slice())
    }

    pub(super) fn dirty_run<'a>(&self, screen: &'a Screen) -> Option<(usize, &'a [u8])> {
        let scan_pos = self.scan_pos as usize;
        let cells = screen.as_slice().iter().zip(&self.shadow).enumerate();
        let (start, _) = cells
            .clone()
            .skip(scan_pos)
            .chain(cells.take(scan_pos))
            .find(|(_, (desired, written))| desired != written)?;
        let desired = screen.as_slice().get(start..)?;
        let len = desired
            .iter()
            .zip(self.shadow.get(start..)?)
            .take_while(|(desired, written)| desired != written)
            .count();
        Some((start, desired.get(..len)?))
    }

    pub(super) fn finish_run(&mut self, screen: &Screen, end: usize) -> FlushState {
        if self.shadow_matches(screen) {
            self.scan_pos = 0;
            FlushState::Complete
        } else {
            self.scan_pos = (end % screen.as_slice().len()) as u16;
            FlushState::Partial
        }
    }

    fn shadow_range_mut(&mut self, position: DisplayPosition, len: usize) -> &mut [u8] {
        let start = position.index() as usize;
        self.shadow
            .get_mut(start..start + len)
            .unwrap_or_else(|| unreachable!("validated display range out of bounds"))
    }

    pub(super) fn begin_display_write(
        &mut self,
        recovery: &mut Recovery,
        position: DisplayPosition,
        len: usize,
    ) {
        self.apply_shadow_invalidation(recovery);
        // The hardware may receive some or all of the data if this write is interrupted.
        self.shadow_range_mut(position, len).fill(UNSYNCED);
    }

    pub(super) fn commit_display_write(&mut self, position: DisplayPosition, values: &[u8]) {
        for (cell, value) in self
            .shadow_range_mut(position, values.len())
            .iter_mut()
            .zip(values)
        {
            *cell = sanitize_display_byte(*value);
        }
    }
}

fn row_end(geometry: ScreenGeometry, y: u8) -> u16 {
    (y as u16 + 1) * geometry.columns() as u16
}

pub(super) fn write_text_position(
    geometry: ScreenGeometry,
    x: u8,
    y: u8,
    values: &[u8],
) -> Result<DisplayPosition, ScreenError> {
    let position = display_position(geometry, x, y)?;
    let len = display_slice_len(values)?;
    let row_end = row_end(geometry, y);
    let Some(end) = position.index().checked_add(len) else {
        return Err(ScreenError::out_of_bounds(position.index(), row_end));
    };
    if end > row_end {
        return Err(ScreenError::out_of_bounds(position.index(), row_end));
    }
    Ok(position)
}

pub(super) fn check_display_range(
    geometry: ScreenGeometry,
    position: u16,
    len: u16,
) -> Result<(), ScreenError> {
    let Some(end) = position.checked_add(len) else {
        return Err(ScreenError::out_of_bounds(position, geometry.len()));
    };
    if end > geometry.len() {
        return Err(ScreenError::out_of_bounds(position, geometry.len()));
    }
    Ok(())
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
