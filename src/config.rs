use core::convert::TryFrom;

use crate::error::ConfigError;
use crate::error::ConfigField;
use crate::error::GeometryError;

pub(crate) const MAX_SCREEN_CELLS: u16 = 480;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum VideoMode {
    Pal,
    Ntsc,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ScreenGeometry {
    columns: u8,
    rows: u8,
    len: u16,
}

impl VideoMode {
    pub const fn geometry(self) -> Option<ScreenGeometry> {
        match self {
            Self::Pal => Some(ScreenGeometry::new_unchecked(30, 16)),
            Self::Ntsc => Some(ScreenGeometry::new_unchecked(30, 13)),
            Self::Auto => None,
        }
    }
}

impl ScreenGeometry {
    pub const fn new(columns: u8, rows: u8) -> Result<Self, GeometryError> {
        if columns == 0 {
            return Err(GeometryError::ZeroColumns);
        }

        if rows == 0 {
            return Err(GeometryError::ZeroRows);
        }

        let geometry = Self::new_unchecked(columns, rows);
        let len = geometry.len;
        if len > MAX_SCREEN_CELLS {
            return Err(GeometryError::TooLarge {
                columns,
                rows,
                cells: len,
                max: MAX_SCREEN_CELLS,
            });
        }

        Ok(geometry)
    }

    const fn new_unchecked(columns: u8, rows: u8) -> Self {
        Self {
            columns,
            rows,
            len: (columns as u16).saturating_mul(rows as u16),
        }
    }

    pub const fn columns(self) -> u8 {
        self.columns
    }

    pub const fn rows(self) -> u8 {
        self.rows
    }

    pub const fn len(self) -> u16 {
        self.len
    }

    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    pub const fn contains(self, x: u8, y: u8) -> bool {
        x < self.columns && y < self.rows
    }

    pub const fn index(self, x: u8, y: u8) -> Option<u16> {
        if self.contains(x, y) {
            self.row_start(y).checked_add(x as u16)
        } else {
            None
        }
    }

    const fn row_start(self, y: u8) -> u16 {
        (y as u16).saturating_mul(self.columns as u16)
    }

    pub(crate) const fn row_end(self, y: u8) -> u16 {
        self.row_start(y).saturating_add(self.columns as u16)
    }
}

impl TryFrom<(u8, u8)> for ScreenGeometry {
    type Error = GeometryError;

    fn try_from(value: (u8, u8)) -> Result<Self, Self::Error> {
        Self::new(value.0, value.1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SyncSource {
    Auto,
    Internal,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BackgroundMode {
    Transparent,
    Gray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Config {
    pub reset_settle_delay_us: u32,
    pub reset_poll_max_tries: u16,
    pub video_mode: VideoMode,
    pub sync_source: SyncSource,
    pub h_offset: i8,
    pub v_offset: i8,
    pub osd_enabled: bool,
    pub invert: bool,
    pub black_level: u8,
    pub white_level: u8,
    pub background_mode: BackgroundMode,
    pub background_gray: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Matches Betaflight behavior.
            reset_settle_delay_us: 200,
            reset_poll_max_tries: 1024,
            video_mode: VideoMode::Auto,
            sync_source: SyncSource::Auto,
            h_offset: 0,
            v_offset: 0,
            osd_enabled: true,
            invert: false,
            black_level: 0,
            white_level: 2,
            background_mode: BackgroundMode::Transparent,
            // 28% brightness (chip default in BF).
            background_gray: 4,
        }
    }
}

impl Config {
    pub fn auto() -> Self {
        Self {
            video_mode: VideoMode::Auto,
            ..Self::default()
        }
    }

    pub fn pal() -> Self {
        Self {
            video_mode: VideoMode::Pal,
            ..Self::default()
        }
    }

    pub fn ntsc() -> Self {
        Self {
            video_mode: VideoMode::Ntsc,
            ..Self::default()
        }
    }

    pub fn with_sync_source(mut self, sync_source: SyncSource) -> Self {
        self.sync_source = sync_source;
        self
    }

    pub fn with_osd_enabled(mut self, enabled: bool) -> Self {
        self.osd_enabled = enabled;
        self
    }

    pub fn with_invert(mut self, invert: bool) -> Self {
        self.invert = invert;
        self
    }

    pub fn with_transparent_background(mut self) -> Self {
        self.background_mode = BackgroundMode::Transparent;
        self
    }

    /// Validate the reset poll count, brightness, background gray, and display offsets.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_reset_poll_max_tries(self.reset_poll_max_tries)?;
        validate_brightness(self.black_level, self.white_level)?;
        validate_background_gray(self.background_gray)?;
        validate_offsets(self.h_offset, self.v_offset)
    }

    pub fn with_gray_background(mut self, gray: u8) -> Result<Self, ConfigError> {
        validate_background_gray(gray)?;
        self.background_mode = BackgroundMode::Gray;
        self.background_gray = gray;
        Ok(self)
    }

    pub fn with_offsets(mut self, h_offset: i8, v_offset: i8) -> Result<Self, ConfigError> {
        validate_offsets(h_offset, v_offset)?;
        self.h_offset = h_offset;
        self.v_offset = v_offset;
        Ok(self)
    }

    pub fn with_brightness(mut self, black: u8, white: u8) -> Result<Self, ConfigError> {
        validate_brightness(black, white)?;
        self.black_level = black;
        self.white_level = white;
        Ok(self)
    }
}

fn validate_reset_poll_max_tries(max_tries: u16) -> Result<(), ConfigError> {
    validate_range(
        ConfigField::ResetPollMaxTries,
        i32::from(max_tries),
        1,
        i32::from(u16::MAX),
    )
}

fn validate_background_gray(gray: u8) -> Result<(), ConfigError> {
    validate_range(ConfigField::BackgroundGray, i32::from(gray), 0, 7)
}

fn validate_offsets(h_offset: i8, v_offset: i8) -> Result<(), ConfigError> {
    validate_range(ConfigField::HOffset, i32::from(h_offset), -32, 31)?;
    validate_range(ConfigField::VOffset, i32::from(v_offset), -16, 15)
}

fn validate_brightness(black: u8, white: u8) -> Result<(), ConfigError> {
    validate_range(ConfigField::BlackLevel, i32::from(black), 0, 3)?;
    validate_range(ConfigField::WhiteLevel, i32::from(white), 0, 3)
}

fn validate_range(field: ConfigField, value: i32, min: i32, max: i32) -> Result<(), ConfigError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(ConfigError::out_of_range(field, min, max, value))
    }
}
