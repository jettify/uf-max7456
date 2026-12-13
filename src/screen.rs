use core::fmt;

use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::error::ScreenError;
use crate::error::ScreenResult;

use crate::registers::sanitize_display_byte;

const SCREEN_BUFFER_LEN: usize = MAX_SCREEN_CELLS as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FlushState {
    /// The screen was already synchronized.
    NoChange,
    /// Dirty cells remain.
    Partial,
    /// A run was written and the screen is now synchronized.
    Complete,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Screen {
    geometry: ScreenGeometry,
    buffer: [u8; SCREEN_BUFFER_LEN],
}

impl fmt::Debug for Screen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Screen")
            .field("geometry", &self.geometry)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for Screen {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "Screen {{ geometry: {}, .. }}", self.geometry);
    }
}

impl Screen {
    pub fn new(geometry: ScreenGeometry) -> Self {
        Self {
            geometry,
            buffer: [b' '; SCREEN_BUFFER_LEN],
        }
    }

    pub fn geometry(&self) -> ScreenGeometry {
        self.geometry
    }

    /// Change the geometry, preserving cells by their linear index.
    pub fn resize(&mut self, geometry: ScreenGeometry) {
        let old_len = self.geometry.len() as usize;
        let new_len = geometry.len() as usize;
        if new_len < old_len {
            self.active_range_mut(new_len, old_len).fill(b' ');
        }
        self.geometry = geometry;
    }

    pub fn clear(&mut self) {
        self.active_slice_mut().fill(b' ');
    }

    pub fn clear_row(&mut self, y: u8) -> ScreenResult<()> {
        let rows = self.geometry.rows();
        if y >= rows {
            return Err(ScreenError::invalid_coordinate(
                0,
                y,
                self.geometry.columns(),
                rows,
            ));
        }
        let start = (y as usize) * self.geometry.columns() as usize;
        let end = start + self.geometry.columns() as usize;
        self.active_range_mut(start, end).fill(b' ');
        Ok(())
    }

    pub fn write_byte(&mut self, x: u8, y: u8, value: u8) -> ScreenResult<()> {
        let index = self.geometry.index(x, y).ok_or_else(|| {
            ScreenError::invalid_coordinate(x, y, self.geometry.columns(), self.geometry.rows())
        })?;
        self.write_cell(index, value)
    }

    pub fn write_bytes(&mut self, x: u8, y: u8, values: &[u8]) -> ScreenResult<()> {
        let position = self.geometry.index(x, y).ok_or_else(|| {
            ScreenError::invalid_coordinate(x, y, self.geometry.columns(), self.geometry.rows())
        })?;
        let len = u16::try_from(values.len())
            .map_err(|_err| ScreenError::input_too_long(values.len(), u16::MAX))?;
        let row_end = (y as u16 + 1) * self.geometry.columns() as u16;
        let end = position
            .checked_add(len)
            .ok_or_else(|| ScreenError::out_of_bounds(position, row_end))?;
        if end > row_end {
            return Err(ScreenError::out_of_bounds(position, row_end));
        }

        let start = position as usize;
        let slice = self.active_range_mut(start, start + values.len());
        for (slot, value) in slice.iter_mut().zip(values.iter().copied()) {
            *slot = sanitize_display_byte(value);
        }
        Ok(())
    }

    pub fn write_str(&mut self, x: u8, y: u8, text: &str) -> ScreenResult<()> {
        self.write_bytes(x, y, text.as_bytes())
    }

    /// Write bytes starting at `(x, y)`, clipping cleanly at the end of the row.
    ///
    /// Returns the number of cells written, or `0` if `(x, y)` is out of bounds.
    pub fn draw_bytes(&mut self, x: u8, y: u8, values: &[u8]) -> usize {
        let Some(position) = self.geometry.index(x, y) else {
            return 0;
        };
        let remaining = usize::from(self.geometry.columns() - x);
        let count = values.len().min(remaining);
        let start = usize::from(position);
        let slice = self.active_range_mut(start, start + count);
        for (slot, value) in slice.iter_mut().zip(values.iter().copied()) {
            *slot = sanitize_display_byte(value);
        }
        count
    }

    /// Write a string starting at `(x, y)`, clipping cleanly at the end of the row.
    ///
    /// Returns the number of cells written, or `0` if `(x, y)` is out of bounds.
    pub fn draw_str(&mut self, x: u8, y: u8, text: &str) -> usize {
        self.draw_bytes(x, y, text.as_bytes())
    }

    /// Return a [`core::fmt::Write`] cursor starting at `(x, y)` that clips at the end of the row.
    pub fn cursor(&mut self, x: u8, y: u8) -> ScreenCursor<'_> {
        ScreenCursor { screen: self, x, y }
    }

    fn write_cell(&mut self, index: u16, value: u8) -> ScreenResult<()> {
        if index >= self.geometry.len() {
            return Err(ScreenError::out_of_bounds(index, self.geometry.len()));
        }
        *self.active_index_mut(index as usize) = sanitize_display_byte(value);
        Ok(())
    }

    pub fn as_slice(&self) -> &[u8] {
        self.buffer
            .get(..self.geometry.len() as usize)
            .unwrap_or_else(|| unreachable!("validated geometry range out of bounds"))
    }

    fn active_slice_mut(&mut self) -> &mut [u8] {
        self.active_range_mut(0, self.geometry.len() as usize)
    }

    fn active_range_mut(&mut self, start: usize, end: usize) -> &mut [u8] {
        self.buffer
            .get_mut(start..end)
            .unwrap_or_else(|| unreachable!("validated range out of bounds"))
    }

    fn active_index_mut(&mut self, index: usize) -> &mut u8 {
        self.buffer
            .get_mut(index)
            .unwrap_or_else(|| unreachable!("validated display index out of bounds"))
    }
}

/// A single-row [`core::fmt::Write`] cursor over a [`Screen`].
///
/// Writes clip cleanly at the end of the row without wrapping or failing.
#[derive(Debug)]
pub struct ScreenCursor<'a> {
    screen: &'a mut Screen,
    x: u8,
    y: u8,
}

impl fmt::Write for ScreenCursor<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let written = self.screen.draw_str(self.x, self.y, s);
        self.x = self.x.saturating_add(written as u8);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::config::VideoMode;
    use crate::registers::END_STRING;

    #[test]
    fn test_new_screen_is_space_filled() {
        let geometry = VideoMode::Pal.geometry().unwrap();
        let screen = Screen::new(geometry);
        assert_eq!(screen.as_slice().first().copied().unwrap(), b' ');
        assert_eq!(screen.as_slice().last().copied().unwrap(), b' ');
    }

    #[test]
    fn test_screen_write_and_clear_row_bounds() {
        let geometry = VideoMode::Pal.geometry().unwrap();
        let mut screen = Screen::new(geometry);

        screen.write_byte(1, 1, b'A').unwrap();
        screen.write_bytes(3, 1, &[b'B', END_STRING]).unwrap();
        assert_eq!(screen.as_slice().get(31).copied().unwrap(), b'A');
        assert_eq!(screen.as_slice().get(33).copied().unwrap(), b'B');
        assert_eq!(screen.as_slice().get(34).copied().unwrap(), b' ');

        screen.clear_row(1).unwrap();
        assert!(
            screen
                .as_slice()
                .get(30..60)
                .unwrap()
                .iter()
                .all(|value| *value == b' ')
        );

        let err = screen.write_byte(30, 0, b'X').err().unwrap();
        assert!(matches!(err, ScreenError::InvalidCoordinate { .. }));
    }

    #[test]
    fn test_resize_preserves_overlap_and_blanks_new_rows() {
        let pal = VideoMode::Pal.geometry().unwrap();
        let ntsc = VideoMode::Ntsc.geometry().unwrap();
        let mut screen = Screen::new(pal);
        screen.write_byte(0, 0, b'A').unwrap();
        screen.write_byte(0, ntsc.rows(), b'B').unwrap();

        screen.resize(ntsc);
        assert_eq!(screen.as_slice().len(), 390);
        assert_eq!(screen.as_slice().first().copied(), Some(b'A'));

        screen.resize(pal);
        assert_eq!(screen.as_slice().len(), 480);
        assert_eq!(screen.as_slice().first().copied(), Some(b'A'));
        assert_eq!(
            screen.as_slice().get(ntsc.len() as usize).copied(),
            Some(b' ')
        );
    }

    #[test]
    fn test_screen_debug_is_compact() {
        extern crate std;

        let geometry = VideoMode::Pal.geometry().unwrap();
        let screen = Screen::new(geometry);
        let formatted = std::format!("{screen:?}");
        assert!(formatted.contains("Screen"));
        assert!(formatted.contains("geometry"));
        assert!(!formatted.contains("buffer"));
    }

    #[test]
    fn test_screen_write_str_and_clipped_draw() {
        let geometry = VideoMode::Pal.geometry().unwrap();
        let mut screen = Screen::new(geometry);

        screen.write_str(0, 0, "OSD").unwrap();
        assert_eq!(screen.as_slice().get(0..3), Some(b"OSD".as_slice()));

        // Clipping at row end does not bleed into the next row.
        let written = screen.draw_str(28, 0, "12345");
        assert_eq!(written, 2);
        assert_eq!(screen.as_slice().get(28..30), Some(b"12".as_slice()));
        assert_eq!(screen.as_slice().get(30).copied(), Some(b' '));

        // Out-of-bounds start writes nothing.
        assert_eq!(screen.draw_bytes(30, 0, b"X"), 0);
        assert_eq!(screen.draw_str(0, 16, "X"), 0);
    }

    #[test]
    fn test_screen_cursor_formats_and_clips_at_row_end() {
        use core::fmt::Write;

        let geometry = VideoMode::Pal.geometry().unwrap();
        let mut screen = Screen::new(geometry);

        write!(screen.cursor(1, 0), "BAT {:>4.1}V", 16.4_f32).unwrap();
        assert_eq!(screen.as_slice().get(1..10), Some(b"BAT 16.4V".as_slice()));

        // Multi-chunk writes advance the cursor and clip cleanly at row end.
        let mut cursor = screen.cursor(27, 1);
        write!(cursor, "AB").unwrap();
        write!(cursor, "CDEF").unwrap();
        assert_eq!(screen.as_slice().get(57..60), Some(b"ABC".as_slice()));
        assert_eq!(screen.as_slice().get(60).copied(), Some(b' '));

        // Out-of-bounds cursor is a no-op.
        write!(screen.cursor(0, 16), "IGNORED").unwrap();
    }
}
