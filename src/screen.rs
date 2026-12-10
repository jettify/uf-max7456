use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::error::ScreenError;
use crate::error::ScreenResult;

use crate::registers::{END_STRING, sanitize_display_byte};

const SCREEN_BUFFER_LEN: usize = MAX_SCREEN_CELLS as usize;
// Display writes sanitize END_STRING, so it always marks an unsynced cell.
const UNSYNCED: u8 = END_STRING;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FlushState {
    /// The screen was already synchronized.
    NoChange,
    /// A run was written and more dirty cells remain.
    Partial,
    /// A run was written and the screen is now synchronized.
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Screen {
    geometry: ScreenGeometry,
    active_len: usize,
    buffer: [u8; SCREEN_BUFFER_LEN],
    synced: [u8; SCREEN_BUFFER_LEN],
    scan_pos: u16,
}

impl Screen {
    pub fn new(geometry: ScreenGeometry) -> Self {
        let active_len = geometry.len() as usize;
        let mut screen = Self {
            geometry,
            active_len,
            buffer: [b' '; SCREEN_BUFFER_LEN],
            synced: [UNSYNCED; SCREEN_BUFFER_LEN],
            scan_pos: 0,
        };
        screen.clear_inactive_tail();
        screen
    }

    pub fn geometry(&self) -> ScreenGeometry {
        self.geometry
    }

    pub fn resize(&mut self, geometry: ScreenGeometry) {
        let old_len = self.active_len;
        let new_len = geometry.len() as usize;
        if new_len > old_len {
            self.active_range_mut(old_len, new_len).fill(b' ');
        }
        self.geometry = geometry;
        self.active_len = new_len;
        self.invalidate();
        self.clear_inactive_tail();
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
        self.active_slice()
    }

    pub fn invalidate(&mut self) {
        self.synced_slice_mut().fill(UNSYNCED);
        self.scan_pos = 0;
    }

    pub fn is_clean(&self) -> bool {
        self.as_slice() == self.synced_slice()
    }

    pub(crate) fn dirty_run(&mut self, geometry: ScreenGeometry) -> Option<(usize, &[u8])> {
        if self.geometry != geometry {
            self.resize(geometry);
        }
        if let Some((start, end)) = self.next_dirty_run() {
            Some((start, self.active_range(start, end)))
        } else {
            self.scan_pos = 0;
            None
        }
    }

    fn next_dirty_run(&self) -> Option<(usize, usize)> {
        let len = self.active_len;
        if len == 0 {
            return None;
        }

        let mut start = None;
        for step in 0..len {
            let index = (self.scan_pos as usize + step) % len;
            if self.buffer.get(index)? != self.synced.get(index)? {
                start = Some(index);
                break;
            }
        }
        let start = start?;

        let mut end = start + 1;
        while end < len && self.buffer.get(end)? != self.synced.get(end)? {
            end += 1;
        }
        Some((start, end))
    }

    pub(crate) fn commit_run(&mut self, start: usize, end: usize) -> FlushState {
        let Self { buffer, synced, .. } = self;
        let buffer = match buffer.get(start..end) {
            Some(slice) => slice,
            None => unreachable!("validated commit range out of bounds"),
        };
        let synced = match synced.get_mut(start..end) {
            Some(slice) => slice,
            None => unreachable!("validated commit range out of bounds"),
        };
        synced.copy_from_slice(buffer);

        self.scan_pos = (end % self.active_len) as u16;
        if self.next_dirty_run().is_some() {
            FlushState::Partial
        } else {
            self.scan_pos = 0;
            FlushState::Complete
        }
    }

    fn clear_inactive_tail(&mut self) {
        self.active_tail_mut().fill(b' ');
        self.synced_tail_mut().fill(UNSYNCED);
    }

    fn synced_slice(&self) -> &[u8] {
        self.synced
            .get(..self.active_len)
            .unwrap_or_else(|| unreachable!("validated geometry range out of bounds"))
    }

    fn active_slice(&self) -> &[u8] {
        self.buffer
            .get(..self.active_len)
            .unwrap_or_else(|| unreachable!("validated geometry range out of bounds"))
    }

    fn active_slice_mut(&mut self) -> &mut [u8] {
        self.buffer
            .get_mut(..self.active_len)
            .unwrap_or_else(|| unreachable!("validated geometry range out of bounds"))
    }

    fn active_tail_mut(&mut self) -> &mut [u8] {
        self.buffer
            .get_mut(self.active_len..)
            .unwrap_or_else(|| unreachable!("validated inactive range out of bounds"))
    }

    fn synced_slice_mut(&mut self) -> &mut [u8] {
        self.synced
            .get_mut(..self.active_len)
            .unwrap_or_else(|| unreachable!("validated geometry range out of bounds"))
    }

    fn synced_tail_mut(&mut self) -> &mut [u8] {
        self.synced
            .get_mut(self.active_len..)
            .unwrap_or_else(|| unreachable!("validated inactive range out of bounds"))
    }

    fn active_range(&self, start: usize, end: usize) -> &[u8] {
        self.buffer
            .get(start..end)
            .unwrap_or_else(|| unreachable!("validated range out of bounds"))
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

    #[test]
    fn test_new_screen_is_dirty_and_space_filled() {
        let geometry = VideoMode::Pal.geometry().unwrap();
        let screen = Screen::new(geometry);
        assert_eq!(screen.as_slice().first().copied().unwrap(), b' ');
        assert_eq!(screen.as_slice().last().copied().unwrap(), b' ');
        assert!(!screen.is_clean());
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
    fn test_resize_marks_dirty_and_preserves_overlap() {
        let mut screen = Screen::new(VideoMode::Pal.geometry().unwrap());
        screen.write_byte(0, 0, b'A').unwrap();
        screen.commit_run(0, screen.active_len);

        screen.resize(VideoMode::Ntsc.geometry().unwrap());

        assert_eq!(screen.geometry().len(), 390);
        assert_eq!(screen.as_slice().first().copied().unwrap(), b'A');
        assert!(!screen.is_clean());
        assert!(screen.as_slice().iter().all(|value| *value != 0));
    }

    #[test]
    fn test_invalidate_marks_dirty() {
        let geometry = VideoMode::Pal.geometry().unwrap();
        let mut screen = Screen::new(geometry);
        screen.commit_run(0, screen.active_len);
        assert!(screen.is_clean());

        screen.write_byte(0, 0, b'Z').unwrap();
        assert!(!screen.is_clean());

        screen.commit_run(0, screen.active_len);
        screen.invalidate();
        assert!(!screen.is_clean());
    }

    #[test]
    fn test_zero_glyph_is_dirty_before_first_flush_and_after_invalidation() {
        let geometry = ScreenGeometry::new(1, 1).unwrap();
        let mut screen = Screen::new(geometry);
        screen.write_byte(0, 0, 0).unwrap();

        assert!(!screen.is_clean());
        assert_eq!(screen.dirty_run(geometry), Some((0, [0].as_slice())));
        assert_eq!(screen.commit_run(0, 1), FlushState::Complete);
        assert!(screen.is_clean());

        screen.invalidate();
        assert!(!screen.is_clean());
        assert_eq!(screen.dirty_run(geometry), Some((0, [0].as_slice())));
    }

    #[test]
    fn test_ntsc_buffer_len_and_tail_is_inactive() {
        let screen = Screen::new(VideoMode::Ntsc.geometry().unwrap());
        assert_eq!(screen.as_slice().len(), 390);
        assert_eq!(screen.buffer.last().copied().unwrap(), b' ');
        assert_eq!(screen.synced.last().copied().unwrap(), END_STRING);
    }
}
