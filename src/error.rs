use core::fmt;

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

impl fmt::Display for ConfigField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::ResetPollMaxTries => "reset_poll_max_tries",
            Self::BlackLevel => "black_level",
            Self::WhiteLevel => "white_level",
            Self::BackgroundGray => "background_gray",
            Self::HOffset => "h_offset",
            Self::VOffset => "v_offset",
            Self::SyncSource => "sync_source",
            Self::VideoMode => "video_mode",
        };
        f.write_str(name)
    }
}

impl fmt::Display for GeometryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroColumns => f.write_str("screen geometry columns must be non-zero"),
            Self::ZeroRows => f.write_str("screen geometry rows must be non-zero"),
            Self::TooLarge {
                columns,
                rows,
                cells,
                max,
            } => write!(
                f,
                "screen geometry {columns}x{rows} ({cells} cells) exceeds maximum of {max} cells"
            ),
        }
    }
}

impl core::error::Error for GeometryError {}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange {
                field,
                min,
                max,
                got,
            } => write!(f, "{field} out of range: got {got}, expected {min}..={max}"),
            Self::Unsupported { field } => write!(f, "unsupported {field} configuration"),
        }
    }
}

impl core::error::Error for ConfigError {}

impl fmt::Display for ScreenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { position, len } => {
                write!(f, "display write out of bounds at {position} (limit {len})")
            }
            Self::InputTooLong { len, max } => {
                write!(f, "input length {len} exceeds maximum of {max}")
            }
            Self::InvalidCoordinate {
                x,
                y,
                columns,
                rows,
            } => write!(
                f,
                "coordinate ({x}, {y}) out of bounds for {columns}x{rows} screen"
            ),
            Self::GeometryMismatch { expected, got } => write!(
                f,
                "screen geometry mismatch: expected {}x{}, got {}x{}",
                expected.columns(),
                expected.rows(),
                got.columns(),
                got.rows()
            ),
        }
    }
}

impl core::error::Error for ScreenError {}

impl<SpiError: fmt::Display> fmt::Display for Error<SpiError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spi(err) => write!(f, "SPI error: {err}"),
            Self::NotFound { osdm } => {
                write!(f, "MAX7456/AT7456E not found (OSDM=0x{osdm:02x})")
            }
            Self::ResetTimeout => f.write_str("timed out waiting for chip reset"),
            Self::NvrBusyTimeout => f.write_str("timed out waiting for character NVM"),
            Self::NvrBusy => f.write_str("character NVM is busy"),
            Self::DisplayClearTimeout => f.write_str("timed out waiting for display clear"),
            Self::GlyphOutOfRange { index, slots } => {
                write!(f, "glyph index {index} out of range ({slots} slots)")
            }
            Self::Config(err) => err.fmt(f),
            Self::Screen(err) => err.fmt(f),
        }
    }
}

impl<SpiError: fmt::Debug + fmt::Display> core::error::Error for Error<SpiError> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Config(err) => Some(err),
            Self::Screen(err) => Some(err),
            _ => None,
        }
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use core::error::Error as CoreError;

    use super::*;

    #[test]
    fn test_error_display_and_source() {
        let cfg = ConfigError::out_of_range(ConfigField::BlackLevel, 0, 3, 5);
        assert_eq!(
            std::format!("{cfg}"),
            "black_level out of range: got 5, expected 0..=3"
        );

        let err: Error<&str> = cfg.into();
        assert_eq!(
            std::format!("{err}"),
            "black_level out of range: got 5, expected 0..=3"
        );
        assert!(err.source().is_some());

        let geom = GeometryError::ZeroColumns;
        assert_eq!(
            std::format!("{geom}"),
            "screen geometry columns must be non-zero"
        );

        let screen_err = ScreenError::invalid_coordinate(30, 0, 30, 16);
        let wrapped: Error<&str> = screen_err.into();
        assert_eq!(
            std::format!("{wrapped}"),
            "coordinate (30, 0) out of bounds for 30x16 screen"
        );
        assert!(wrapped.source().is_some());

        let not_found: Error<&str> = Error::NotFound { osdm: 0xff };
        assert_eq!(
            std::format!("{not_found}"),
            "MAX7456/AT7456E not found (OSDM=0xff)"
        );
        assert!(not_found.source().is_none());
    }
}
