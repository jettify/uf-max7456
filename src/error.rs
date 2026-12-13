use crate::config::ScreenGeometry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ConfigField {
    ResetPollMaxTries,
    BlackLevel,
    WhiteLevel,
    BackgroundGray,
    HOffset,
    VOffset,
    SyncSource,
    VideoMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum GeometryError {
    ZeroColumns,
    ZeroRows,
    TooLarge {
        columns: u8,
        rows: u8,
        cells: u16,
        max: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ConfigError {
    OutOfRange {
        field: ConfigField,
        min: i32,
        max: i32,
        got: i32,
    },
    Unsupported {
        field: ConfigField,
    },
}

impl ConfigError {
    pub const fn out_of_range(field: ConfigField, min: i32, max: i32, got: i32) -> Self {
        Self::OutOfRange {
            field,
            min,
            max,
            got,
        }
    }

    pub const fn unsupported(field: ConfigField) -> Self {
        Self::Unsupported { field }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ScreenError {
    OutOfBounds {
        position: u16,
        len: u16,
    },
    InputTooLong {
        len: usize,
        max: u16,
    },
    InvalidCoordinate {
        x: u8,
        y: u8,
        columns: u8,
        rows: u8,
    },
    GeometryMismatch {
        expected: ScreenGeometry,
        got: ScreenGeometry,
    },
}

impl ScreenError {
    pub const fn out_of_bounds(position: u16, len: u16) -> Self {
        Self::OutOfBounds { position, len }
    }

    pub const fn input_too_long(len: usize, max: u16) -> Self {
        Self::InputTooLong { len, max }
    }

    pub const fn invalid_coordinate(x: u8, y: u8, columns: u8, rows: u8) -> Self {
        Self::InvalidCoordinate {
            x,
            y,
            columns,
            rows,
        }
    }

    pub const fn geometry_mismatch(expected: ScreenGeometry, got: ScreenGeometry) -> Self {
        Self::GeometryMismatch { expected, got }
    }
}

pub type ScreenResult<T> = Result<T, ScreenError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error<SpiError> {
    Spi(SpiError),
    NotFound { osdm: u8 },
    ResetTimeout,
    NvrBusyTimeout,
    NvrBusy,
    DisplayClearTimeout,
    GlyphOutOfRange { index: u16, slots: u16 },
    Config(ConfigError),
    Screen(ScreenError),
}

impl<SpiError> From<ConfigError> for Error<SpiError> {
    fn from(value: ConfigError) -> Self {
        Self::Config(value)
    }
}

impl<SpiError> From<ScreenError> for Error<SpiError> {
    fn from(value: ScreenError) -> Self {
        Self::Screen(value)
    }
}
