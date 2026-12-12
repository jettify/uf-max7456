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

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Screen {
    geometry: ScreenGeometry,
    buffer: [u8; SCREEN_BUFFER_LEN],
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
}
