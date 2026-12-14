use core::fmt;
use core::ops::Range;

use crate::config::Config;
use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::config::VideoMode;
use crate::error::Error;
use crate::registers;

mod async_driver;
mod blocking_driver;
mod encoding;
mod state;
#[cfg(test)]
mod tests;

pub use self::async_driver::Max7456Async;
pub use self::blocking_driver::Max7456Blocking;

const NVR_BUSY_POLL_TRIES: u16 = 32;
const DISPLAY_CLEAR_POLL_TRIES: u16 = 128;
const GLYPH_NVR_POLL_INTERVAL_MS: u32 = 1;
const GLYPH_NVR_POLL_TRIES: u16 = 51;
const GLYPH_OSD_DISABLE_SETTLE_US: u32 = 30;
pub const GLYPH_BYTES: usize = 54;
const DISPLAY_BATCH_CELLS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DeviceType {
    Max7456,
    At7456e,
}

impl DeviceType {
    pub(super) fn glyph_range<SpiError>(
        self,
        start: u16,
        len: usize,
    ) -> Result<Range<u16>, Error<SpiError>> {
        let slots = match self {
            Self::Max7456 => 256,
            Self::At7456e => 512,
        };
        if start >= slots {
            return Err(Error::GlyphOutOfRange {
                index: start,
                slots,
            });
        }
        let end = u16::try_from(len)
            .ok()
            .and_then(|len| start.checked_add(len))
            .filter(|end| *end <= slots)
            .ok_or(Error::GlyphOutOfRange {
                index: slots,
                slots,
            })?;
        Ok(start..end)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RuntimeState {
    pub device_type: DeviceType,
    pub video_mode: VideoMode,
    pub geometry: ScreenGeometry,
    pub vm0: u8,
    pub vm1: u8,
    pub dmm: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DisplayPosition {
    index: u16,
}

impl DisplayPosition {
    pub const fn index(self) -> u16 {
        self.index
    }

    pub(crate) const fn from_index(index: u16) -> Self {
        Self { index }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Status {
    raw: u8,
}

impl Status {
    pub const fn from_raw(raw: u8) -> Self {
        Self { raw }
    }

    pub const fn raw(self) -> u8 {
        self.raw
    }

    pub const fn video_lost(self) -> bool {
        (self.raw & registers::STAT_LOS) != 0
    }

    pub const fn pal(self) -> bool {
        !self.video_lost() && (self.raw & registers::STAT_PAL) != 0
    }

    pub const fn ntsc(self) -> bool {
        !self.video_lost() && (self.raw & registers::STAT_NTSC) != 0
    }

    pub const fn nvr_busy(self) -> bool {
        (self.raw & registers::STAT_NVR_BUSY) != 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Uninitialized;

#[derive(Clone, PartialEq, Eq)]
pub struct Configured {
    pub(super) config: Config,
    pub(super) runtime: RuntimeState,
    pub(super) batch_display_writes: bool,
    pub(super) shadow: [u8; MAX_SCREEN_CELLS as usize],
    pub(super) scan_pos: usize,
}

#[derive(Debug)]
pub struct InitError<Driver, SpiError> {
    pub driver: Driver,
    pub error: Error<SpiError>,
}

impl<Driver, SpiError> InitError<Driver, SpiError> {
    pub fn into_parts(self) -> (Driver, Error<SpiError>) {
        (self.driver, self.error)
    }

    pub fn error(&self) -> &Error<SpiError> {
        &self.error
    }

    pub fn driver(&self) -> &Driver {
        &self.driver
    }
}

impl<Driver, SpiError> From<InitError<Driver, SpiError>> for Error<SpiError> {
    fn from(value: InitError<Driver, SpiError>) -> Self {
        value.error
    }
}

impl<Driver, SpiError: fmt::Display> fmt::Display for InitError<Driver, SpiError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl<Driver: fmt::Debug, SpiError: fmt::Debug + fmt::Display> core::error::Error
    for InitError<Driver, SpiError>
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        self.error.source()
    }
}
