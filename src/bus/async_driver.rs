use core::ops::Range;

use embedded_hal_async::delay::DelayNs as AsyncDelayNs;
use embedded_hal_async::spi::Operation as AsyncOperation;
use embedded_hal_async::spi::SpiDevice as AsyncSpiDevice;

use super::Configured;
use super::DISPLAY_BATCH_CELLS;
use super::DISPLAY_CLEAR_POLL_TRIES;
use super::DeviceType;
use super::DisplayPosition;
use super::GLYPH_BYTES;
use super::GLYPH_NVR_POLL_INTERVAL_MS;
use super::GLYPH_NVR_POLL_TRIES;
use super::GLYPH_OSD_DISABLE_SETTLE_US;
use super::InitError;
use super::NVR_BUSY_POLL_TRIES;
use super::RuntimeState;
use super::Status;
use super::Uninitialized;
use super::encoding::ConfigRegisters;
use super::encoding::detected_video_mode;
use super::encoding::display_batch_payload;
use super::encoding::glyph_address;
use super::encoding::runtime_state_from_config;
use super::state::Recovery;
use super::state::RuntimeUpdate;
use super::state::display_position;
use super::state::display_range;
use super::state::display_slice_len;
use super::state::write_text_position;
use crate::config::BackgroundMode;
use crate::config::Config;
use crate::config::ScreenGeometry;
use crate::config::VideoMode;
use crate::error::Error;
use crate::error::ScreenError;
use crate::registers;
use crate::registers::sanitize_display_byte;
use crate::screen::FlushState;
use crate::screen::Screen;

#[derive(Debug)]
pub struct Max7456Async<SPI, State = Uninitialized> {
    pub(crate) bus: SPI,
    state: State,
    recovery: Recovery,
}

impl<SPI> Max7456Async<SPI, Uninitialized> {
    pub fn new(bus: SPI) -> Self {
        Self {
            bus,
            state: Uninitialized,
            recovery: Recovery::default(),
        }
    }
}

impl<SPI, State> Max7456Async<SPI, State> {
    /// Borrow the SPI device and invalidate any tracked display contents.
    ///
    /// Restore any register settings you change before using the driver's display methods.
    pub fn bus(&mut self) -> &mut SPI {
        self.recovery.invalidate_shadow();
        &mut self.bus
    }

    pub fn release(self) -> SPI {
        self.bus
    }
}

impl<SPI> Max7456Async<SPI, Configured> {
    pub fn state(&self) -> RuntimeState {
        self.state.runtime
    }

    pub fn geometry(&self) -> ScreenGeometry {
        self.state.runtime.geometry
    }

    pub fn position(&self, x: u8, y: u8) -> Result<DisplayPosition, ScreenError> {
        display_position(self.geometry(), x, y)
    }

    /// Opt in to streaming display payloads of up to 64 cells per SPI transaction.
    ///
    /// Disabled by default pending hardware verification. Confirm support on your OSD
    /// before enabling this mode.
    pub fn set_display_write_batching(&mut self, enabled: bool) {
        self.state.batch_display_writes = enabled;
    }

    /// Return whether batched display writes are enabled.
    pub fn display_write_batching(&self) -> bool {
        self.state.batch_display_writes
    }

    pub fn screen(&self) -> Screen {
        Screen::new(self.geometry())
    }

    /// Return whether the tracked display contents match this screen's geometry and cells.
    pub fn is_synced(&self, screen: &Screen) -> bool {
        self.state.is_synced(screen, &self.recovery)
    }

    /// Forget the display contents so the next flush redraws the screen.
    pub fn invalidate_display(&mut self) {
        self.state.invalidate_display(&mut self.recovery);
    }
}

impl<SPI, State> Max7456Async<SPI, State>
where
    SPI: AsyncSpiDevice,
{
    fn init_error(self, error: Error<SPI::Error>) -> InitError<Self, SPI::Error> {
        InitError {
            driver: self,
            error,
        }
    }

    /// Write a register directly. Display data writes, clears, and resets
    /// invalidate the tracked display contents. Restore any register settings
    /// you change before using the driver's display methods.
    pub async fn raw_write_register(
        &mut self,
        register: u8,
        value: u8,
    ) -> Result<(), Error<SPI::Error>> {
        self.recover_pending_write().await?;
        self.recovery.record_raw_write(register, value);
        self.write_bytes(&[register, value]).await
    }

    pub async fn raw_read_register(&mut self, register: u8) -> Result<u8, Error<SPI::Error>> {
        self.recover_display_write().await?;
        let mut value = [0_u8];
        let address = [register | registers::READ];
        let mut ops = [
            AsyncOperation::Write(&address),
            AsyncOperation::Read(&mut value),
        ];
        self.bus.transaction(&mut ops).await.map_err(Error::Spi)?;
        Ok(value[0])
    }

    pub async fn read_status(&mut self) -> Result<Status, Error<SPI::Error>> {
        self.raw_read_register(registers::STAT)
            .await
            .map(Status::from_raw)
    }

    async fn write_end_string(&mut self) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::END_STRING]).await
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Error<SPI::Error>> {
        let mut ops = [AsyncOperation::Write(bytes)];
        self.bus.transaction(&mut ops).await.map_err(Error::Spi)
    }

    async fn recover_display_write(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(dmm) = self.recovery.dmm_restore {
            self.write_end_string().await?;
            self.write_bytes(&[registers::DMM, dmm]).await?;
            self.recovery.dmm_restore = None;
        }
        Ok(())
    }

    async fn recover_pending_write(&mut self) -> Result<(), Error<SPI::Error>> {
        self.recover_display_write().await?;
        self.wait_for_pending_display_clear().await?;
        if self.recovery.vm0_restore.is_some() {
            if self.read_status().await?.nvr_busy() {
                return Err(Error::NvrBusy);
            }
            self.restore_vm0().await?;
        }
        self.restore_config().await
    }

    async fn write_registers(
        &mut self,
        writes: impl IntoIterator<Item = (u8, u8)>,
    ) -> Result<(), Error<SPI::Error>> {
        for (register, value) in writes {
            self.write_bytes(&[register, value]).await?;
        }
        Ok(())
    }

    async fn restore_config(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(registers) = self.recovery.config_restore {
            self.write_registers(registers.writes()).await?;
            self.recovery.config_restore = None;
        }
        Ok(())
    }

    async fn wait_for_reset(&mut self, max_tries: u16) -> Result<(), Error<SPI::Error>> {
        for _ in 0..max_tries {
            if self.raw_read_register(registers::VM0).await? & registers::VM0_RESET == 0 {
                return Ok(());
            }
        }
        Err(Error::ResetTimeout)
    }

    async fn display_clear_complete(&mut self) -> Result<bool, Error<SPI::Error>> {
        let dmm = self.raw_read_register(registers::DMM).await?;
        Ok(self.recovery.display_clear_complete(dmm))
    }

    async fn wait_for_pending_display_clear(&mut self) -> Result<(), Error<SPI::Error>> {
        if !self.recovery.display_clear_pending {
            return Ok(());
        }
        for _ in 0..DISPLAY_CLEAR_POLL_TRIES {
            if self.display_clear_complete().await? {
                return Ok(());
            }
        }
        Err(Error::DisplayClearTimeout)
    }

    async fn restore_vm0(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(vm0) = self.recovery.vm0_restore {
            self.write_bytes(&[registers::VM0, vm0]).await?;
            self.recovery.vm0_restore = None;
        }
        Ok(())
    }

    async fn detect_device_type(&mut self) -> Result<DeviceType, Error<SPI::Error>> {
        self.raw_write_register(registers::VM0, 0).await?;
        self.wait_nvr_idle(NVR_BUSY_POLL_TRIES).await?;
        for _ in 0..3 {
            self.raw_write_register(registers::CMAL, registers::CMAL_CA8_BIT)
                .await?;
            let cmal = self.raw_read_register(registers::CMAL).await?;
            if (cmal & registers::CMAL_CA8_BIT) != 0 {
                return Ok(DeviceType::At7456e);
            }
        }
        Ok(DeviceType::Max7456)
    }

    async fn wait_nvr_idle(&mut self, max_tries: u16) -> Result<(), Error<SPI::Error>> {
        for _ in 0..max_tries {
            let stat = self.read_status().await?;
            if !stat.nvr_busy() {
                return Ok(());
            }
        }
        Err(Error::NvrBusyTimeout)
    }
}

impl<SPI> Max7456Async<SPI, Uninitialized>
where
    SPI: AsyncSpiDevice,
{
    pub async fn init<DelayNs>(
        mut self,
        delay: &mut DelayNs,
        config: Config,
    ) -> Result<Max7456Async<SPI, Configured>, InitError<Self, SPI::Error>>
    where
        DelayNs: AsyncDelayNs,
    {
        if let Err(error) = config.validate() {
            return Err(self.init_error(error.into()));
        }

        if let Err(e) = self.write_end_string().await {
            return Err(self.init_error(e));
        }

        let osdm = match self.raw_read_register(registers::OSDM).await {
            Ok(v) => v,
            Err(e) => return Err(self.init_error(e)),
        };
        if osdm != registers::OSDM_DEFAULT {
            return Err(self.init_error(Error::NotFound { osdm }));
        }

        let device_type = match self.detect_device_type().await {
            Ok(v) => v,
            Err(e) => return Err(self.init_error(e)),
        };

        if let Err(e) = self
            .raw_write_register(registers::VM0, registers::VM0_RESET)
            .await
        {
            return Err(self.init_error(e));
        }
        delay.delay_us(config.reset_settle_delay_us).await;
        if let Err(e) = self.wait_for_reset(config.reset_poll_max_tries).await {
            return Err(self.init_error(e));
        }
        let initialized = resolve_video_mode_async(&mut self, config.video_mode)
            .await
            .and_then(|mode| {
                runtime_state_from_config(device_type, config, mode).map_err(Error::from)
            });
        let state = match initialized {
            Ok(state) => state,
            Err(error) => return Err(self.init_error(error)),
        };
        if let Err(e) = self
            .write_registers(ConfigRegisters::new(config, state).writes())
            .await
        {
            return Err(self.init_error(e));
        }
        Ok(Max7456Async {
            bus: self.bus,
            state: Configured::new(config, state),
            recovery: Recovery::default(),
        })
    }
}

impl<SPI> Max7456Async<SPI, Configured>
where
    SPI: AsyncSpiDevice,
{
    /// Program one 12 × 18 glyph into nonvolatile character memory.
    ///
    /// The overlay is disabled while the glyph is written and its previous VM0
    /// value is restored once character memory is idle. After an interrupted
    /// write, the next register or display write retries that restoration.
    pub async fn write_glyph(
        &mut self,
        delay: &mut impl AsyncDelayNs,
        index: u16,
        data: &[u8; GLYPH_BYTES],
    ) -> Result<(), Error<SPI::Error>> {
        self.write_glyphs(delay, index, core::slice::from_ref(data))
            .await
    }

    /// Program consecutive 12 × 18 glyphs into nonvolatile character memory.
    ///
    /// The entire range is checked before I/O. An empty slice does nothing.
    /// The overlay stays disabled for the batch, and its previous VM0 value is
    /// restored once character memory is idle. If an upload fails partway,
    /// glyphs already programmed remain in character memory. After cancellation,
    /// the next register or display write restores VM0 once NVM is idle.
    pub async fn write_glyphs(
        &mut self,
        delay: &mut impl AsyncDelayNs,
        start: u16,
        glyphs: &[[u8; GLYPH_BYTES]],
    ) -> Result<(), Error<SPI::Error>> {
        if glyphs.is_empty() {
            return Ok(());
        }
        let indices = self
            .state
            .runtime
            .device_type
            .glyph_range(start, glyphs.len())?;
        self.wait_display_clear(delay).await?;
        self.finish_glyph_write(delay).await?;
        self.restore_config().await?;
        let vm0 = self.raw_read_register(registers::VM0).await?;
        self.recovery.vm0_restore = Some(vm0);

        let write = self.program_glyphs(delay, vm0, indices, glyphs).await;
        if matches!(write, Err(Error::NvrBusyTimeout)) {
            // Leave VM0 restoration pending until NVM is ready.
            return write;
        }
        let finish = self.finish_glyph_write(delay).await;
        write.and(finish)
    }

    async fn program_glyphs(
        &mut self,
        delay: &mut impl AsyncDelayNs,
        vm0: u8,
        indices: Range<u16>,
        glyphs: &[[u8; GLYPH_BYTES]],
    ) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::VM0, vm0 & !registers::VM0_OSD_ENABLE])
            .await?;
        // AT7456E can take tens of microseconds to disable the overlay.
        delay.delay_us(GLYPH_OSD_DISABLE_SETTLE_US).await;
        for (index, glyph) in indices.zip(glyphs) {
            self.wait_glyph_nvr_idle(delay).await?;
            self.program_glyph(index, glyph).await?;
        }
        Ok(())
    }

    async fn program_glyph(
        &mut self,
        index: u16,
        data: &[u8; GLYPH_BYTES],
    ) -> Result<(), Error<SPI::Error>> {
        let (character, bank) = glyph_address(index);
        self.write_bytes(&[registers::CMAH, character]).await?;
        for (offset, &value) in (0_u8..).zip(data) {
            self.write_bytes(&[registers::CMAL, bank | offset]).await?;
            self.write_bytes(&[registers::CMDI, value]).await?;
        }
        self.write_bytes(&[registers::CMM, registers::CMM_WRITE_NVR])
            .await
    }

    async fn finish_glyph_write(
        &mut self,
        delay: &mut impl AsyncDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        self.wait_glyph_nvr_idle(delay).await?;
        self.restore_vm0().await
    }

    async fn wait_glyph_nvr_idle(
        &mut self,
        delay: &mut impl AsyncDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        for attempt in 0..GLYPH_NVR_POLL_TRIES {
            if attempt != 0 {
                delay.delay_ms(GLYPH_NVR_POLL_INTERVAL_MS).await;
            }
            if !self.read_status().await?.nvr_busy() {
                return Ok(());
            }
        }
        Err(Error::NvrBusyTimeout)
    }

    async fn wait_display_clear(
        &mut self,
        delay: &mut impl AsyncDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        for attempt in 0..GLYPH_NVR_POLL_TRIES {
            if attempt != 0 {
                delay.delay_ms(GLYPH_NVR_POLL_INTERVAL_MS).await;
            }
            if self.display_clear_complete().await? {
                return Ok(());
            }
        }
        Err(Error::DisplayClearTimeout)
    }

    /// Reapply the last successful configuration if the chip appears to have reset.
    ///
    /// Returns `true` after reapplying the configuration. The display shadow is
    /// invalidated so the next flush redraws the frame. The active video mode is
    /// preserved. In automatic mode, call [`Self::refresh_video_mode`] to check
    /// the input separately.
    pub async fn reinit_if_stalled(
        &mut self,
        delay: &mut impl AsyncDelayNs,
    ) -> Result<bool, Error<SPI::Error>> {
        let config = self.state.config;
        let expected = self.state.config_registers();
        // raw_read_register sends the terminator as part of any tracked DMM recovery.
        if self.recovery.dmm_restore.is_none() {
            self.write_end_string().await?;
        }
        let vm0 = self.raw_read_register(registers::VM0).await?;
        let glyph_pending = self.recovery.vm0_restore.is_some();
        if self.recovery.config_restore.is_none()
            && expected.vm0_matches_state(self.state.runtime.device_type, vm0, glyph_pending)
            && (!expected.needs_secondary_stall_checks(glyph_pending)
                || self.stall_registers_match(expected).await?)
        {
            if glyph_pending {
                self.finish_glyph_write(delay).await?;
            }
            return Ok(false);
        }

        self.invalidate_display();
        delay.delay_us(config.reset_settle_delay_us).await;
        self.wait_for_reset(config.reset_poll_max_tries).await?;
        let osdm = self.raw_read_register(registers::OSDM).await?;
        if osdm != registers::OSDM_DEFAULT {
            return Err(Error::NotFound { osdm });
        }
        self.wait_display_clear(delay).await?;
        self.wait_glyph_nvr_idle(delay).await?;
        self.recovery.config_restore = Some(expected);
        self.recovery.vm0_restore = None;
        self.restore_config().await?;
        Ok(true)
    }

    async fn stall_registers_match(
        &mut self,
        expected: ConfigRegisters,
    ) -> Result<bool, Error<SPI::Error>> {
        for check in expected.stall_checks() {
            let observed = self.raw_read_register(check.register).await?;
            if !check.matches(observed) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Check the video input when configured for automatic detection.
    ///
    /// Returns the new active video mode when it changes. A lost signal
    /// preserves the current mode. After a change, resize the screen using
    /// [`Self::geometry`] before drawing the next frame.
    pub async fn refresh_video_mode(&mut self) -> Result<Option<VideoMode>, Error<SPI::Error>> {
        if self.state.config.video_mode != VideoMode::Auto {
            return Ok(None);
        }
        self.set_video_mode(VideoMode::Auto).await
    }

    /// Select a fixed video mode or resume automatic input detection.
    ///
    /// Returns the new active mode if it changes. Selecting automatic mode
    /// with no input preserves the current active mode until a later refresh.
    pub async fn set_video_mode(
        &mut self,
        mode: VideoMode,
    ) -> Result<Option<VideoMode>, Error<SPI::Error>> {
        let status = if mode == VideoMode::Auto {
            Some(self.read_status().await?)
        } else {
            None
        };
        let Some(update) = self.state.plan_video_mode(mode, status)? else {
            self.state.config.video_mode = mode;
            return Ok(None);
        };
        let resolved = update.runtime.video_mode;
        self.apply_runtime_update(update).await?;
        Ok(Some(resolved))
    }

    /// Set the black and white levels (both 0–3) for all display rows.
    pub async fn set_brightness(&mut self, black: u8, white: u8) -> Result<(), Error<SPI::Error>> {
        let update = self.state.plan_brightness(black, white)?;
        self.apply_runtime_update(update).await
    }

    /// Set the horizontal and vertical offsets using the same units as [`Config::with_offsets`].
    pub async fn set_offsets(
        &mut self,
        horizontal: i8,
        vertical: i8,
    ) -> Result<(), Error<SPI::Error>> {
        let update = self.state.plan_offsets(horizontal, vertical)?;
        self.apply_runtime_update(update).await
    }

    /// Set the background mode and gray level (0–7).
    ///
    /// The gray level also applies when the chip generates its own video.
    pub async fn set_background(
        &mut self,
        mode: BackgroundMode,
        gray: u8,
    ) -> Result<(), Error<SPI::Error>> {
        let update = self.state.plan_background(mode, gray)?;
        self.apply_runtime_update(update).await
    }

    /// Enable or hide the overlay without clearing the display cells.
    pub async fn set_osd_enabled(&mut self, enabled: bool) -> Result<(), Error<SPI::Error>> {
        let update = self.state.plan_osd_enabled(enabled);
        self.apply_runtime_update(update).await
    }

    pub async fn set_invert(&mut self, invert: bool) -> Result<(), Error<SPI::Error>> {
        let update = self.state.plan_invert(invert);
        self.apply_runtime_update(update).await
    }

    async fn apply_runtime_update(
        &mut self,
        update: RuntimeUpdate<impl IntoIterator<Item = (u8, u8)>>,
    ) -> Result<(), Error<SPI::Error>> {
        self.recover_pending_write().await?;
        // Restore the last committed configuration if SPI fails or the write is cancelled.
        self.recovery.config_restore = Some(self.state.config_registers());
        self.write_registers(update.writes).await?;
        self.recovery.config_restore = None;
        self.state
            .commit_runtime_settings(update.config, update.runtime, &mut self.recovery);
        Ok(())
    }

    /// Clear hardware display memory and wait for the clear bit to reset.
    ///
    /// Returns [`Error::DisplayClearTimeout`] if the bit stays set. After a
    /// timeout, SPI error, or cancellation, the next driver write checks for
    /// completion before proceeding. The next flush redraws the screen.
    pub async fn clear_display(&mut self) -> Result<(), Error<SPI::Error>> {
        let dmm = self.state.runtime.dmm;
        self.raw_write_register(registers::DMM, dmm | registers::DMM_CLEAR_DISPLAY)
            .await?;
        self.wait_for_pending_display_clear().await
    }

    async fn prepare_flush(&mut self, screen: &Screen) -> Result<(), Error<SPI::Error>> {
        self.state.check_geometry(screen)?;
        if self.recovery.has_pending_restore() {
            self.recover_pending_write().await?;
        }
        self.state.apply_shadow_invalidation(&mut self.recovery);
        Ok(())
    }

    /// Write the next contiguous dirty run.
    ///
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub async fn flush_next(&mut self, screen: &Screen) -> Result<FlushState, Error<SPI::Error>> {
        self.prepare_flush(screen).await?;
        let Some(run) = self.state.next_dirty_run(screen) else {
            return Ok(FlushState::NoChange);
        };
        self.write_display_run_at(run.position, run.values).await?;
        Ok(self.state.finish_run(screen, run))
    }

    /// Write up to `max_cells` dirty cells, including across multiple runs.
    ///
    /// A zero budget performs no SPI I/O. It returns [`FlushState::Partial`] if cells
    /// are dirty or configuration recovery is pending, or [`FlushState::NoChange`]
    /// if the screen is synchronized.
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub async fn flush_chunk(
        &mut self,
        screen: &Screen,
        max_cells: usize,
    ) -> Result<FlushState, Error<SPI::Error>> {
        if max_cells == 0 {
            return Ok(self.state.flush_status(screen, &self.recovery)?);
        }
        self.prepare_flush(screen).await?;
        let mut remaining = max_cells;
        loop {
            let Some(run) = self.state.next_chunk_run(screen, remaining) else {
                return Ok(FlushState::NoChange);
            };
            self.write_display_run_at(run.position, run.values).await?;
            remaining = remaining.saturating_sub(run.values.len());
            let state = self.state.finish_run(screen, run);
            if state == FlushState::Complete || remaining == 0 {
                return Ok(state);
            }
        }
    }

    /// Write all dirty cells to the display.
    ///
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub async fn flush(&mut self, screen: &Screen) -> Result<(), Error<SPI::Error>> {
        self.flush_chunk(screen, self.geometry().len() as usize)
            .await?;
        Ok(())
    }

    pub async fn write_display_byte(
        &mut self,
        position: DisplayPosition,
        value: u8,
    ) -> Result<(), Error<SPI::Error>> {
        display_range(self.geometry(), position.index(), 1)?;
        self.recover_pending_write().await?;
        self.state
            .begin_display_write(&mut self.recovery, position, 1)?;
        self.set_display_address(position.index()).await?;
        self.write_bytes(&[registers::DMDI, sanitize_display_byte(value)])
            .await?;
        self.state.commit_display_write(position, &[value])?;
        Ok(())
    }

    pub async fn write_display_run_at(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        let len = display_slice_len(values)?;
        let addresses = display_range(self.geometry(), position.index(), len)?;
        if values.is_empty() {
            return Ok(());
        }
        if self.state.batch_display_writes {
            for (address, values) in addresses
                .step_by(DISPLAY_BATCH_CELLS)
                .zip(values.chunks(DISPLAY_BATCH_CELLS))
            {
                self.write_display_batch(DisplayPosition::from_index(address), values)
                    .await?;
            }
            return Ok(());
        }
        if let [value] = values {
            return self.write_display_byte(position, *value).await;
        }

        self.recover_pending_write().await?;
        self.state
            .begin_display_write(&mut self.recovery, position, values.len())?;
        self.enable_display_auto_increment().await?;
        self.set_display_address(position.index()).await?;
        for value in values {
            self.write_bytes(&[registers::DMDI, sanitize_display_byte(*value)])
                .await?;
        }
        self.write_end_string().await?;
        self.restore_dmm().await?;
        self.state.commit_display_write(position, values)?;
        Ok(())
    }

    async fn write_display_batch(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        if let [value] = values {
            return self.write_display_byte(position, *value).await;
        }

        let mut buffer = [registers::END_STRING; DISPLAY_BATCH_CELLS + 1];
        let payload = display_batch_payload(&mut buffer, values);
        self.recover_pending_write().await?;
        self.state
            .begin_display_write(&mut self.recovery, position, values.len())?;
        self.set_display_address(position.index()).await?;
        self.enable_display_auto_increment().await?;
        self.write_bytes(payload).await?;
        self.restore_dmm().await?;
        self.state.commit_display_write(position, values)?;
        Ok(())
    }

    pub async fn write_char(&mut self, x: u8, y: u8, value: u8) -> Result<(), Error<SPI::Error>> {
        let position = self.position(x, y)?;
        self.write_display_byte(position, value).await
    }

    pub async fn write_text(
        &mut self,
        x: u8,
        y: u8,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        let position = write_text_position(self.state.runtime.geometry, x, y, values)?;
        self.write_display_run_at(position, values).await
    }

    pub async fn clear_row(&mut self, y: u8) -> Result<(), Error<SPI::Error>> {
        let state = self.state.runtime;
        let position = display_position(state.geometry, 0, y)?;
        let spaces = [b' '; 30];
        let row = spaces
            .get(..state.geometry.columns() as usize)
            .unwrap_or(&spaces);
        self.write_display_run_at(position, row).await
    }

    async fn set_display_address(&mut self, position: u16) -> Result<(), Error<SPI::Error>> {
        let [high, low] = position.to_be_bytes();
        self.write_bytes(&[registers::DMAH, high]).await?;
        self.write_bytes(&[registers::DMAL, low]).await
    }

    async fn enable_display_auto_increment(&mut self) -> Result<(), Error<SPI::Error>> {
        let dmm = self.state.runtime.dmm;
        // Record the restore before I/O so a failed write or dropped future can recover.
        self.recovery.dmm_restore = Some(dmm);
        self.write_bytes(&[registers::DMM, dmm | registers::DMM_AUTO_INCREMENT])
            .await
    }

    async fn restore_dmm(&mut self) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::DMM, self.state.runtime.dmm])
            .await?;
        self.recovery.dmm_restore = None;
        Ok(())
    }
}

async fn resolve_video_mode_async<SPI, State>(
    max7456: &mut Max7456Async<SPI, State>,
    requested: VideoMode,
) -> Result<VideoMode, Error<SPI::Error>>
where
    SPI: AsyncSpiDevice,
{
    match requested {
        VideoMode::Pal | VideoMode::Ntsc => Ok(requested),
        VideoMode::Auto => {
            Ok(detected_video_mode(max7456.read_status().await?).unwrap_or(VideoMode::Pal))
        }
    }
}
