use core::fmt;
use embedded_hal::delay::DelayNs as BlockingDelayNs;
use embedded_hal::spi::Operation as BlockingOperation;
use embedded_hal::spi::SpiDevice as BlockingSpiDevice;
use embedded_hal_async::delay::DelayNs as AsyncDelayNs;
use embedded_hal_async::spi::Operation as AsyncOperation;
use embedded_hal_async::spi::SpiDevice as AsyncSpiDevice;

use crate::config::BackgroundMode;
use crate::config::Config;
use crate::config::MAX_SCREEN_CELLS;
use crate::config::ScreenGeometry;
use crate::config::SyncSource;
use crate::config::VideoMode;
use crate::error::ConfigError;
use crate::error::ConfigField;
use crate::error::Error;
use crate::error::ScreenError;
use crate::registers;
use crate::registers::sanitize_display_byte;
use crate::screen::{FlushState, Screen};

const NVR_BUSY_POLL_TRIES: u16 = 32;
const DISPLAY_CLEAR_POLL_TRIES: u16 = 128;
const GLYPH_NVR_POLL_INTERVAL_MS: u32 = 1;
const GLYPH_NVR_POLL_TRIES: u16 = 51;
const GLYPH_OSD_DISABLE_SETTLE_US: u32 = 30;
pub const GLYPH_BYTES: usize = 54;
const DISPLAY_BATCH_CELLS: usize = 64;
// VM0 bit 7 is reserved on MAX7456 and selects external composite sync on AT7456E.
const MAX7456_VM0_MASK: u8 = 0x7f;
// Display writes sanitize END_STRING, so it can mark a cell with unknown contents.
const UNSYNCED: u8 = registers::END_STRING;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DeviceType {
    Max7456,
    At7456e,
}

impl DeviceType {
    fn validate_glyph_range<SpiError>(self, start: u16, len: usize) -> Result<(), Error<SpiError>> {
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
        if len > usize::from(slots - start) {
            return Err(Error::GlyphOutOfRange {
                index: slots,
                slots,
            });
        }
        Ok(())
    }
}

fn glyph_address(index: u16) -> (u8, u8) {
    let [low, high] = index.to_le_bytes();
    (low, high * registers::CMAL_CA8_BIT)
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
    config: Config,
    runtime: RuntimeState,
    batch_display_writes: bool,
    shadow: [u8; MAX_SCREEN_CELLS as usize],
    scan_pos: u16,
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
    fn new(config: Config, runtime: RuntimeState) -> Self {
        Self {
            config,
            runtime,
            batch_display_writes: false,
            shadow: [UNSYNCED; MAX_SCREEN_CELLS as usize],
            scan_pos: 0,
        }
    }

    fn check_geometry(&self, screen: &Screen) -> Result<(), ScreenError> {
        let expected = self.runtime.geometry;
        let got = screen.geometry();
        if expected != got {
            return Err(ScreenError::geometry_mismatch(expected, got));
        }
        Ok(())
    }

    fn invalidate_display(&mut self) {
        self.shadow.fill(UNSYNCED);
        self.scan_pos = 0;
    }

    fn is_synced(&self, screen: &Screen) -> bool {
        self.runtime.geometry == screen.geometry()
            && self.shadow.get(..screen.as_slice().len()) == Some(screen.as_slice())
    }

    fn dirty_run<'a>(&self, screen: &'a Screen) -> Option<(usize, &'a [u8])> {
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

    fn finish_run(&mut self, screen: &Screen, end: usize) -> FlushState {
        if self.is_synced(screen) {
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

    fn commit_display_write(&mut self, position: DisplayPosition, values: &[u8]) {
        for (cell, value) in self
            .shadow_range_mut(position, values.len())
            .iter_mut()
            .zip(values)
        {
            *cell = sanitize_display_byte(*value);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ConfigRegisters {
    vm0: u8,
    vm1: u8,
    dmm: u8,
    offsets: [(u8, u8); 2],
    brightness: u8,
}

impl ConfigRegisters {
    fn new(config: Config, runtime: RuntimeState) -> Self {
        Self {
            vm0: runtime.vm0,
            vm1: runtime.vm1,
            dmm: runtime.dmm,
            offsets: offset_writes(config),
            brightness: brightness_register(config.black_level, config.white_level),
        }
    }

    fn writes(self) -> impl Iterator<Item = (u8, u8)> {
        [(registers::VM0, self.vm0)]
            .into_iter()
            .chain(self.offsets)
            .chain([(registers::VM1, self.vm1), (registers::DMM, self.dmm)])
            .chain(brightness_writes(self.brightness))
    }

    fn stall_checks(self) -> [(u8, u8, u8); 5] {
        let [(hos, horizontal), (vos, vertical)] = self.offsets;
        [
            (registers::RB0, self.brightness, 0x0f),
            (registers::VM1, self.vm1, 0xff),
            // Ignore reserved bits and the transient display clear command.
            (
                registers::DMM,
                self.dmm,
                0x7f & !registers::DMM_CLEAR_DISPLAY_VERT,
            ),
            (hos, horizontal, 0x3f),
            (vos, vertical, 0x1f),
        ]
    }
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

#[derive(Debug)]
pub struct Max7456Async<SPI, State = Uninitialized> {
    pub(crate) bus: SPI,
    state: State,
    pending_dmm_restore: Option<u8>,
    pending_vm0_restore: Option<u8>,
    pending_display_clear: bool,
    pending_config_restore: Option<ConfigRegisters>,
    // Raw access is available in every typestate. Defer clearing the configured
    // shadow until the next use, and report it as invalid in the meantime.
    shadow_invalidated: bool,
}

impl<SPI> Max7456Async<SPI, Uninitialized> {
    pub fn new(bus: SPI) -> Self {
        Self {
            bus,
            state: Uninitialized,
            pending_dmm_restore: None,
            pending_vm0_restore: None,
            pending_display_clear: false,
            pending_config_restore: None,
            shadow_invalidated: false,
        }
    }
}

impl<SPI, State> Max7456Async<SPI, State> {
    /// Borrow the SPI device and invalidate any tracked display contents.
    ///
    /// Restore any register settings you change before using the driver's display methods.
    pub fn bus(&mut self) -> &mut SPI {
        self.shadow_invalidated = true;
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
        self.pending_config_restore.is_none()
            && !self.shadow_invalidated
            && self.state.is_synced(screen)
    }

    /// Forget the display contents so the next flush redraws the screen.
    pub fn invalidate_display(&mut self) {
        self.state.invalidate_display();
        self.shadow_invalidated = false;
    }

    fn begin_display_write(&mut self, position: DisplayPosition, len: usize) {
        if self.shadow_invalidated {
            self.invalidate_display();
        }
        // The hardware may receive some or all of the data if this write is interrupted.
        self.state.shadow_range_mut(position, len).fill(UNSYNCED);
    }
}

#[derive(Debug)]
pub struct Max7456Blocking<SPI, State = Uninitialized> {
    pub(crate) bus: SPI,
    state: State,
    pending_dmm_restore: Option<u8>,
    pending_vm0_restore: Option<u8>,
    pending_display_clear: bool,
    pending_config_restore: Option<ConfigRegisters>,
    // Raw access is available in every typestate. Defer clearing the configured
    // shadow until the next use, and report it as invalid in the meantime.
    shadow_invalidated: bool,
}

impl<SPI> Max7456Blocking<SPI, Uninitialized> {
    pub fn new(bus: SPI) -> Self {
        Self {
            bus,
            state: Uninitialized,
            pending_dmm_restore: None,
            pending_vm0_restore: None,
            pending_display_clear: false,
            pending_config_restore: None,
            shadow_invalidated: false,
        }
    }
}

impl<SPI, State> Max7456Blocking<SPI, State> {
    /// Borrow the SPI device and invalidate any tracked display contents.
    ///
    /// Restore any register settings you change before using the driver's display methods.
    pub fn bus(&mut self) -> &mut SPI {
        self.shadow_invalidated = true;
        &mut self.bus
    }

    pub fn release(self) -> SPI {
        self.bus
    }
}

impl<SPI> Max7456Blocking<SPI, Configured> {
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
        self.pending_config_restore.is_none()
            && !self.shadow_invalidated
            && self.state.is_synced(screen)
    }

    /// Forget the display contents so the next flush redraws the screen.
    pub fn invalidate_display(&mut self) {
        self.state.invalidate_display();
        self.shadow_invalidated = false;
    }

    fn begin_display_write(&mut self, position: DisplayPosition, len: usize) {
        if self.shadow_invalidated {
            self.invalidate_display();
        }
        // The hardware may receive some or all of the data if this write is interrupted.
        self.state.shadow_range_mut(position, len).fill(UNSYNCED);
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
        // A failed or cancelled SPI write may still have started the clear.
        self.pending_display_clear =
            register == registers::DMM && value & registers::DMM_CLEAR_DISPLAY != 0;
        self.shadow_invalidated |= self.pending_display_clear
            || register == registers::DMDI
            || (register == registers::VM0 && value & registers::VM0_RESET != 0);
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
        if let Some(dmm) = self.pending_dmm_restore {
            self.write_end_string().await?;
            self.write_bytes(&[registers::DMM, dmm]).await?;
            self.pending_dmm_restore = None;
        }
        Ok(())
    }

    async fn recover_pending_write(&mut self) -> Result<(), Error<SPI::Error>> {
        self.recover_display_write().await?;
        self.wait_for_pending_display_clear().await?;
        if self.pending_vm0_restore.is_some() {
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
        if let Some(registers) = self.pending_config_restore {
            self.write_registers(registers.writes()).await?;
            self.pending_config_restore = None;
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
        self.pending_display_clear = dmm & registers::DMM_CLEAR_DISPLAY != 0;
        Ok(!self.pending_display_clear)
    }

    async fn wait_for_pending_display_clear(&mut self) -> Result<(), Error<SPI::Error>> {
        if !self.pending_display_clear {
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
        if let Some(vm0) = self.pending_vm0_restore {
            self.write_bytes(&[registers::VM0, vm0]).await?;
            self.pending_vm0_restore = None;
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
            pending_dmm_restore: None,
            pending_vm0_restore: None,
            pending_display_clear: false,
            pending_config_restore: None,
            shadow_invalidated: false,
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
        self.state
            .runtime
            .device_type
            .validate_glyph_range(start, glyphs.len())?;
        self.wait_display_clear(delay).await?;
        self.finish_glyph_write(delay).await?;
        self.restore_config().await?;
        let vm0 = self.raw_read_register(registers::VM0).await?;
        self.pending_vm0_restore = Some(vm0);

        let write = self.program_glyphs(delay, vm0, start, glyphs).await;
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
        start: u16,
        glyphs: &[[u8; GLYPH_BYTES]],
    ) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::VM0, vm0 & !registers::VM0_OSD_ENABLE])
            .await?;
        // AT7456E can take tens of microseconds to disable the overlay.
        delay.delay_us(GLYPH_OSD_DISABLE_SETTLE_US).await;
        for (offset, glyph) in glyphs.iter().enumerate() {
            self.wait_glyph_nvr_idle(delay).await?;
            self.program_glyph(start + offset as u16, glyph).await?;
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
        for (offset, value) in data.iter().copied().enumerate() {
            self.write_bytes(&[registers::CMAL, bank | offset as u8])
                .await?;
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
        let expected = ConfigRegisters::new(config, self.state.runtime);
        // raw_read_register sends the terminator as part of any tracked DMM recovery.
        if self.pending_dmm_restore.is_none() {
            self.write_end_string().await?;
        }
        let vm0 = self.raw_read_register(registers::VM0).await?;
        let vm0_matches = vm0_matches(self.state.runtime.device_type, vm0, expected.vm0);
        // NTSC with the overlay disabled can have the same VM0 as a reset chip.
        if self.pending_config_restore.is_none()
            && vm0_matches
            && (expected.vm0 != 0 || self.stall_registers_match(expected).await?)
        {
            if self.pending_vm0_restore.is_some() {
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
        self.pending_config_restore = Some(expected);
        self.pending_vm0_restore = None;
        self.restore_config().await?;
        Ok(true)
    }

    async fn stall_registers_match(
        &mut self,
        expected: ConfigRegisters,
    ) -> Result<bool, Error<SPI::Error>> {
        for (register, value, mask) in expected.stall_checks() {
            if self.raw_read_register(register).await? & mask != value {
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
        let active = self.state.runtime.video_mode;
        let resolved = match mode {
            VideoMode::Auto => detected_video_mode(self.read_status().await?).unwrap_or(active),
            mode => mode,
        };
        if resolved == active {
            self.state.config.video_mode = mode;
            return Ok(None);
        }

        let config = Config {
            video_mode: mode,
            ..self.state.config
        };
        let state = runtime_state_from_config(self.state.runtime.device_type, config, resolved)?;
        self.write_runtime_registers([(registers::VM0, state.vm0)])
            .await?;
        self.state.config = config;
        self.state.runtime = state;
        self.invalidate_display();
        Ok(Some(resolved))
    }

    /// Set the black and white levels (both 0–3) for all display rows.
    pub async fn set_brightness(&mut self, black: u8, white: u8) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_brightness(black, white)?;
        self.write_runtime_registers(brightness_writes(brightness_register(black, white)))
            .await?;
        self.state.config = config;
        Ok(())
    }

    /// Set the horizontal and vertical offsets using the same units as [`Config::with_offsets`].
    pub async fn set_offsets(
        &mut self,
        horizontal: i8,
        vertical: i8,
    ) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_offsets(horizontal, vertical)?;
        self.write_runtime_registers(offset_writes(config)).await?;
        self.state.config = config;
        Ok(())
    }

    /// Set the background mode and gray level (0–7).
    ///
    /// The gray level also applies when the chip generates its own video.
    pub async fn set_background(
        &mut self,
        mode: BackgroundMode,
        gray: u8,
    ) -> Result<(), Error<SPI::Error>> {
        let config = Config {
            background_mode: mode,
            ..self.state.config.with_gray_background(gray)?
        };
        let vm1 = vm1_value(config);
        self.write_runtime_registers([(registers::VM1, vm1)])
            .await?;
        self.state.config = config;
        self.state.runtime.vm1 = vm1;
        Ok(())
    }

    /// Enable or hide the overlay without clearing the display cells.
    pub async fn set_osd_enabled(&mut self, enabled: bool) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_osd_enabled(enabled);
        let vm0 = vm0_value(config, self.state.runtime.video_mode);
        self.write_runtime_registers([(registers::VM0, vm0)])
            .await?;
        self.state.config = config;
        self.state.runtime.vm0 = vm0;
        Ok(())
    }

    pub async fn set_invert(&mut self, invert: bool) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_invert(invert);
        let dmm = dmm_value(config);
        self.write_runtime_registers([(registers::DMM, dmm)])
            .await?;
        if self.state.runtime.dmm != dmm {
            self.invalidate_display();
        }
        self.state.config = config;
        self.state.runtime.dmm = dmm;
        Ok(())
    }

    async fn write_runtime_registers(
        &mut self,
        writes: impl IntoIterator<Item = (u8, u8)>,
    ) -> Result<(), Error<SPI::Error>> {
        self.recover_pending_write().await?;
        // Restore the last committed configuration if SPI fails or the write is cancelled.
        self.pending_config_restore =
            Some(ConfigRegisters::new(self.state.config, self.state.runtime));
        self.write_registers(writes).await?;
        self.pending_config_restore = None;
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
        if self.pending_config_restore.is_some() {
            self.recover_pending_write().await?;
        }
        if self.shadow_invalidated {
            self.invalidate_display();
        }
        Ok(())
    }

    /// Write the next contiguous dirty run.
    ///
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub async fn flush_next(&mut self, screen: &Screen) -> Result<FlushState, Error<SPI::Error>> {
        self.prepare_flush(screen).await?;
        let Some((start, values)) = self.state.dirty_run(screen) else {
            self.state.scan_pos = 0;
            return Ok(FlushState::NoChange);
        };
        self.write_display_run_at(DisplayPosition::from_index(start as u16), values)
            .await?;
        Ok(self.state.finish_run(screen, start + values.len()))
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
            self.state.check_geometry(screen)?;
            return Ok(if self.is_synced(screen) {
                FlushState::NoChange
            } else {
                FlushState::Partial
            });
        }
        self.prepare_flush(screen).await?;
        let mut remaining = max_cells;
        loop {
            let Some((start, values)) = self.state.dirty_run(screen) else {
                self.state.scan_pos = 0;
                return Ok(FlushState::NoChange);
            };
            let limit = if self.state.batch_display_writes {
                remaining.min(DISPLAY_BATCH_CELLS)
            } else {
                remaining
            };
            let written = values.len().min(limit);
            let (values, _) = values.split_at(written);
            self.write_display_run_at(DisplayPosition::from_index(start as u16), values)
                .await?;
            remaining -= written;
            let state = self.state.finish_run(screen, start + written);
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
        check_display_range(self.geometry(), position.index(), 1)?;
        self.recover_pending_write().await?;
        self.begin_display_write(position, 1);
        self.set_display_address(position.index()).await?;
        self.write_bytes(&[registers::DMDI, sanitize_display_byte(value)])
            .await?;
        self.state.commit_display_write(position, &[value]);
        Ok(())
    }

    pub async fn write_display_run_at(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        let len = display_slice_len(values)?;
        check_display_range(self.geometry(), position.index(), len)?;
        if values.is_empty() {
            return Ok(());
        }
        if self.state.batch_display_writes {
            for (index, values) in values.chunks(DISPLAY_BATCH_CELLS).enumerate() {
                let address = position.index() + (index * DISPLAY_BATCH_CELLS) as u16;
                self.write_display_batch(DisplayPosition::from_index(address), values)
                    .await?;
            }
            return Ok(());
        }
        if let [value] = values {
            return self.write_display_byte(position, *value).await;
        }

        self.recover_pending_write().await?;
        self.begin_display_write(position, values.len());
        self.enable_display_auto_increment().await?;
        self.set_display_address(position.index()).await?;
        for value in values {
            self.write_bytes(&[registers::DMDI, sanitize_display_byte(*value)])
                .await?;
        }
        self.write_end_string().await?;
        self.restore_dmm().await?;
        self.state.commit_display_write(position, values);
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
        self.begin_display_write(position, values.len());
        self.set_display_address(position.index()).await?;
        self.enable_display_auto_increment().await?;
        self.write_bytes(payload).await?;
        self.restore_dmm().await?;
        self.state.commit_display_write(position, values);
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
        self.write_display_run_at(position, &spaces).await
    }

    async fn set_display_address(&mut self, position: u16) -> Result<(), Error<SPI::Error>> {
        let [high, low] = position.to_be_bytes();
        self.write_bytes(&[registers::DMAH, high]).await?;
        self.write_bytes(&[registers::DMAL, low]).await
    }

    async fn enable_display_auto_increment(&mut self) -> Result<(), Error<SPI::Error>> {
        let dmm = self.state.runtime.dmm;
        // Record the restore before I/O so a failed write or dropped future can recover.
        self.pending_dmm_restore = Some(dmm);
        self.write_bytes(&[registers::DMM, dmm | registers::DMM_AUTO_INCREMENT])
            .await
    }

    async fn restore_dmm(&mut self) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::DMM, self.state.runtime.dmm])
            .await?;
        self.pending_dmm_restore = None;
        Ok(())
    }
}

impl<SPI, State> Max7456Blocking<SPI, State>
where
    SPI: BlockingSpiDevice,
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
    pub fn raw_write_register(&mut self, register: u8, value: u8) -> Result<(), Error<SPI::Error>> {
        self.recover_pending_write()?;
        // A failed SPI write may still have started the clear.
        self.pending_display_clear =
            register == registers::DMM && value & registers::DMM_CLEAR_DISPLAY != 0;
        self.shadow_invalidated |= self.pending_display_clear
            || register == registers::DMDI
            || (register == registers::VM0 && value & registers::VM0_RESET != 0);
        self.write_bytes(&[register, value])
    }

    pub fn raw_read_register(&mut self, register: u8) -> Result<u8, Error<SPI::Error>> {
        self.recover_display_write()?;
        let mut value = [0_u8];
        let address = [register | registers::READ];
        let mut ops = [
            BlockingOperation::Write(&address),
            BlockingOperation::Read(&mut value),
        ];
        self.bus.transaction(&mut ops).map_err(Error::Spi)?;
        Ok(value[0])
    }

    pub fn read_status(&mut self) -> Result<Status, Error<SPI::Error>> {
        self.raw_read_register(registers::STAT)
            .map(Status::from_raw)
    }

    fn write_end_string(&mut self) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::END_STRING])
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Error<SPI::Error>> {
        let mut ops = [BlockingOperation::Write(bytes)];
        self.bus.transaction(&mut ops).map_err(Error::Spi)
    }

    fn recover_display_write(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(dmm) = self.pending_dmm_restore {
            self.write_end_string()?;
            self.write_bytes(&[registers::DMM, dmm])?;
            self.pending_dmm_restore = None;
        }
        Ok(())
    }

    fn recover_pending_write(&mut self) -> Result<(), Error<SPI::Error>> {
        self.recover_display_write()?;
        self.wait_for_pending_display_clear()?;
        if self.pending_vm0_restore.is_some() {
            if self.read_status()?.nvr_busy() {
                return Err(Error::NvrBusy);
            }
            self.restore_vm0()?;
        }
        self.restore_config()
    }

    fn write_registers(
        &mut self,
        writes: impl IntoIterator<Item = (u8, u8)>,
    ) -> Result<(), Error<SPI::Error>> {
        for (register, value) in writes {
            self.write_bytes(&[register, value])?;
        }
        Ok(())
    }

    fn restore_config(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(registers) = self.pending_config_restore {
            self.write_registers(registers.writes())?;
            self.pending_config_restore = None;
        }
        Ok(())
    }

    fn wait_for_reset(&mut self, max_tries: u16) -> Result<(), Error<SPI::Error>> {
        for _ in 0..max_tries {
            if self.raw_read_register(registers::VM0)? & registers::VM0_RESET == 0 {
                return Ok(());
            }
        }
        Err(Error::ResetTimeout)
    }

    fn display_clear_complete(&mut self) -> Result<bool, Error<SPI::Error>> {
        let dmm = self.raw_read_register(registers::DMM)?;
        self.pending_display_clear = dmm & registers::DMM_CLEAR_DISPLAY != 0;
        Ok(!self.pending_display_clear)
    }

    fn wait_for_pending_display_clear(&mut self) -> Result<(), Error<SPI::Error>> {
        if !self.pending_display_clear {
            return Ok(());
        }
        for _ in 0..DISPLAY_CLEAR_POLL_TRIES {
            if self.display_clear_complete()? {
                return Ok(());
            }
        }
        Err(Error::DisplayClearTimeout)
    }

    fn restore_vm0(&mut self) -> Result<(), Error<SPI::Error>> {
        if let Some(vm0) = self.pending_vm0_restore {
            self.write_bytes(&[registers::VM0, vm0])?;
            self.pending_vm0_restore = None;
        }
        Ok(())
    }

    fn detect_device_type(&mut self) -> Result<DeviceType, Error<SPI::Error>> {
        self.raw_write_register(registers::VM0, 0)?;
        self.wait_nvr_idle(NVR_BUSY_POLL_TRIES)?;
        for _ in 0..3 {
            self.raw_write_register(registers::CMAL, registers::CMAL_CA8_BIT)?;
            let cmal = self.raw_read_register(registers::CMAL)?;
            if (cmal & registers::CMAL_CA8_BIT) != 0 {
                return Ok(DeviceType::At7456e);
            }
        }
        Ok(DeviceType::Max7456)
    }

    fn wait_nvr_idle(&mut self, max_tries: u16) -> Result<(), Error<SPI::Error>> {
        for _ in 0..max_tries {
            let stat = self.read_status()?;
            if !stat.nvr_busy() {
                return Ok(());
            }
        }
        Err(Error::NvrBusyTimeout)
    }
}

impl<SPI> Max7456Blocking<SPI, Uninitialized>
where
    SPI: BlockingSpiDevice,
{
    pub fn init<DelayNs>(
        mut self,
        delay: &mut DelayNs,
        config: Config,
    ) -> Result<Max7456Blocking<SPI, Configured>, InitError<Self, SPI::Error>>
    where
        DelayNs: BlockingDelayNs,
    {
        if let Err(error) = config.validate() {
            return Err(self.init_error(error.into()));
        }

        if let Err(e) = self.write_end_string() {
            return Err(self.init_error(e));
        }

        let osdm = match self.raw_read_register(registers::OSDM) {
            Ok(v) => v,
            Err(e) => return Err(self.init_error(e)),
        };
        if osdm != registers::OSDM_DEFAULT {
            return Err(self.init_error(Error::NotFound { osdm }));
        }

        let device_type = match self.detect_device_type() {
            Ok(v) => v,
            Err(e) => return Err(self.init_error(e)),
        };

        if let Err(e) = self.raw_write_register(registers::VM0, registers::VM0_RESET) {
            return Err(self.init_error(e));
        }
        delay.delay_us(config.reset_settle_delay_us);
        if let Err(e) = self.wait_for_reset(config.reset_poll_max_tries) {
            return Err(self.init_error(e));
        }
        let initialized =
            resolve_video_mode_blocking(&mut self, config.video_mode).and_then(|mode| {
                runtime_state_from_config(device_type, config, mode).map_err(Error::from)
            });
        let state = match initialized {
            Ok(state) => state,
            Err(error) => return Err(self.init_error(error)),
        };
        if let Err(e) = self.write_registers(ConfigRegisters::new(config, state).writes()) {
            return Err(self.init_error(e));
        }
        Ok(Max7456Blocking {
            bus: self.bus,
            state: Configured::new(config, state),
            pending_dmm_restore: None,
            pending_vm0_restore: None,
            pending_display_clear: false,
            pending_config_restore: None,
            shadow_invalidated: false,
        })
    }
}

impl<SPI> Max7456Blocking<SPI, Configured>
where
    SPI: BlockingSpiDevice,
{
    /// Program one 12 × 18 glyph into nonvolatile character memory.
    ///
    /// The overlay is disabled while the glyph is written and its previous VM0
    /// value is restored once character memory is idle. After an interrupted
    /// write, the next register or display write retries that restoration.
    pub fn write_glyph(
        &mut self,
        delay: &mut impl BlockingDelayNs,
        index: u16,
        data: &[u8; GLYPH_BYTES],
    ) -> Result<(), Error<SPI::Error>> {
        self.write_glyphs(delay, index, core::slice::from_ref(data))
    }

    /// Program consecutive 12 × 18 glyphs into nonvolatile character memory.
    ///
    /// The entire range is checked before I/O. An empty slice does nothing.
    /// The overlay stays disabled for the batch, and its previous VM0 value is
    /// restored once character memory is idle. If an upload fails partway,
    /// glyphs already programmed remain in character memory.
    pub fn write_glyphs(
        &mut self,
        delay: &mut impl BlockingDelayNs,
        start: u16,
        glyphs: &[[u8; GLYPH_BYTES]],
    ) -> Result<(), Error<SPI::Error>> {
        if glyphs.is_empty() {
            return Ok(());
        }
        self.state
            .runtime
            .device_type
            .validate_glyph_range(start, glyphs.len())?;
        self.wait_display_clear(delay)?;
        self.finish_glyph_write(delay)?;
        self.restore_config()?;
        let vm0 = self.raw_read_register(registers::VM0)?;
        self.pending_vm0_restore = Some(vm0);

        let write = self.program_glyphs(delay, vm0, start, glyphs);
        if matches!(write, Err(Error::NvrBusyTimeout)) {
            // Leave VM0 restoration pending until NVM is ready.
            return write;
        }
        let finish = self.finish_glyph_write(delay);
        write.and(finish)
    }

    fn program_glyphs(
        &mut self,
        delay: &mut impl BlockingDelayNs,
        vm0: u8,
        start: u16,
        glyphs: &[[u8; GLYPH_BYTES]],
    ) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::VM0, vm0 & !registers::VM0_OSD_ENABLE])?;
        // AT7456E can take tens of microseconds to disable the overlay.
        delay.delay_us(GLYPH_OSD_DISABLE_SETTLE_US);
        for (offset, glyph) in glyphs.iter().enumerate() {
            self.wait_glyph_nvr_idle(delay)?;
            self.program_glyph(start + offset as u16, glyph)?;
        }
        Ok(())
    }

    fn program_glyph(
        &mut self,
        index: u16,
        data: &[u8; GLYPH_BYTES],
    ) -> Result<(), Error<SPI::Error>> {
        let (character, bank) = glyph_address(index);
        self.write_bytes(&[registers::CMAH, character])?;
        for (offset, value) in data.iter().copied().enumerate() {
            self.write_bytes(&[registers::CMAL, bank | offset as u8])?;
            self.write_bytes(&[registers::CMDI, value])?;
        }
        self.write_bytes(&[registers::CMM, registers::CMM_WRITE_NVR])
    }

    fn finish_glyph_write(
        &mut self,
        delay: &mut impl BlockingDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        self.wait_glyph_nvr_idle(delay)?;
        self.restore_vm0()
    }

    fn wait_glyph_nvr_idle(
        &mut self,
        delay: &mut impl BlockingDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        for attempt in 0..GLYPH_NVR_POLL_TRIES {
            if attempt != 0 {
                delay.delay_ms(GLYPH_NVR_POLL_INTERVAL_MS);
            }
            if !self.read_status()?.nvr_busy() {
                return Ok(());
            }
        }
        Err(Error::NvrBusyTimeout)
    }

    fn wait_display_clear(
        &mut self,
        delay: &mut impl BlockingDelayNs,
    ) -> Result<(), Error<SPI::Error>> {
        for attempt in 0..GLYPH_NVR_POLL_TRIES {
            if attempt != 0 {
                delay.delay_ms(GLYPH_NVR_POLL_INTERVAL_MS);
            }
            if self.display_clear_complete()? {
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
    pub fn reinit_if_stalled(
        &mut self,
        delay: &mut impl BlockingDelayNs,
    ) -> Result<bool, Error<SPI::Error>> {
        let config = self.state.config;
        let expected = ConfigRegisters::new(config, self.state.runtime);
        // raw_read_register sends the terminator as part of any tracked DMM recovery.
        if self.pending_dmm_restore.is_none() {
            self.write_end_string()?;
        }
        let vm0 = self.raw_read_register(registers::VM0)?;
        let vm0_matches = vm0_matches(self.state.runtime.device_type, vm0, expected.vm0);
        // NTSC with the overlay disabled can have the same VM0 as a reset chip.
        if self.pending_config_restore.is_none()
            && vm0_matches
            && (expected.vm0 != 0 || self.stall_registers_match(expected)?)
        {
            if self.pending_vm0_restore.is_some() {
                self.finish_glyph_write(delay)?;
            }
            return Ok(false);
        }

        self.invalidate_display();
        delay.delay_us(config.reset_settle_delay_us);
        self.wait_for_reset(config.reset_poll_max_tries)?;
        let osdm = self.raw_read_register(registers::OSDM)?;
        if osdm != registers::OSDM_DEFAULT {
            return Err(Error::NotFound { osdm });
        }
        self.wait_display_clear(delay)?;
        self.wait_glyph_nvr_idle(delay)?;
        self.pending_config_restore = Some(expected);
        self.pending_vm0_restore = None;
        self.restore_config()?;
        Ok(true)
    }

    fn stall_registers_match(
        &mut self,
        expected: ConfigRegisters,
    ) -> Result<bool, Error<SPI::Error>> {
        for (register, value, mask) in expected.stall_checks() {
            if self.raw_read_register(register)? & mask != value {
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
    pub fn refresh_video_mode(&mut self) -> Result<Option<VideoMode>, Error<SPI::Error>> {
        if self.state.config.video_mode != VideoMode::Auto {
            return Ok(None);
        }
        self.set_video_mode(VideoMode::Auto)
    }

    /// Select a fixed video mode or resume automatic input detection.
    ///
    /// Returns the new active mode if it changes. Selecting automatic mode
    /// with no input preserves the current active mode until a later refresh.
    pub fn set_video_mode(
        &mut self,
        mode: VideoMode,
    ) -> Result<Option<VideoMode>, Error<SPI::Error>> {
        let active = self.state.runtime.video_mode;
        let resolved = match mode {
            VideoMode::Auto => detected_video_mode(self.read_status()?).unwrap_or(active),
            mode => mode,
        };
        if resolved == active {
            self.state.config.video_mode = mode;
            return Ok(None);
        }

        let config = Config {
            video_mode: mode,
            ..self.state.config
        };
        let state = runtime_state_from_config(self.state.runtime.device_type, config, resolved)?;
        self.write_runtime_registers([(registers::VM0, state.vm0)])?;
        self.state.config = config;
        self.state.runtime = state;
        self.invalidate_display();
        Ok(Some(resolved))
    }

    /// Set the black and white levels (both 0–3) for all display rows.
    pub fn set_brightness(&mut self, black: u8, white: u8) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_brightness(black, white)?;
        self.write_runtime_registers(brightness_writes(brightness_register(black, white)))?;
        self.state.config = config;
        Ok(())
    }

    /// Set the horizontal and vertical offsets using the same units as [`Config::with_offsets`].
    pub fn set_offsets(&mut self, horizontal: i8, vertical: i8) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_offsets(horizontal, vertical)?;
        self.write_runtime_registers(offset_writes(config))?;
        self.state.config = config;
        Ok(())
    }

    /// Set the background mode and gray level (0–7).
    ///
    /// The gray level also applies when the chip generates its own video.
    pub fn set_background(
        &mut self,
        mode: BackgroundMode,
        gray: u8,
    ) -> Result<(), Error<SPI::Error>> {
        let config = Config {
            background_mode: mode,
            ..self.state.config.with_gray_background(gray)?
        };
        let vm1 = vm1_value(config);
        self.write_runtime_registers([(registers::VM1, vm1)])?;
        self.state.config = config;
        self.state.runtime.vm1 = vm1;
        Ok(())
    }

    /// Enable or hide the overlay without clearing the display cells.
    pub fn set_osd_enabled(&mut self, enabled: bool) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_osd_enabled(enabled);
        let vm0 = vm0_value(config, self.state.runtime.video_mode);
        self.write_runtime_registers([(registers::VM0, vm0)])?;
        self.state.config = config;
        self.state.runtime.vm0 = vm0;
        Ok(())
    }

    pub fn set_invert(&mut self, invert: bool) -> Result<(), Error<SPI::Error>> {
        let config = self.state.config.with_invert(invert);
        let dmm = dmm_value(config);
        self.write_runtime_registers([(registers::DMM, dmm)])?;
        if self.state.runtime.dmm != dmm {
            self.invalidate_display();
        }
        self.state.config = config;
        self.state.runtime.dmm = dmm;
        Ok(())
    }

    fn write_runtime_registers(
        &mut self,
        writes: impl IntoIterator<Item = (u8, u8)>,
    ) -> Result<(), Error<SPI::Error>> {
        self.recover_pending_write()?;
        // Restore the last committed configuration if SPI fails or the write is cancelled.
        self.pending_config_restore =
            Some(ConfigRegisters::new(self.state.config, self.state.runtime));
        self.write_registers(writes)?;
        self.pending_config_restore = None;
        Ok(())
    }

    /// Clear hardware display memory and wait for the clear bit to reset.
    ///
    /// Returns [`Error::DisplayClearTimeout`] if the bit stays set. After a
    /// timeout or SPI error, the next driver write checks for completion before
    /// proceeding. The next flush redraws the screen.
    pub fn clear_display(&mut self) -> Result<(), Error<SPI::Error>> {
        let dmm = self.state.runtime.dmm;
        self.raw_write_register(registers::DMM, dmm | registers::DMM_CLEAR_DISPLAY)?;
        self.wait_for_pending_display_clear()
    }

    fn prepare_flush(&mut self, screen: &Screen) -> Result<(), Error<SPI::Error>> {
        self.state.check_geometry(screen)?;
        if self.pending_config_restore.is_some() {
            self.recover_pending_write()?;
        }
        if self.shadow_invalidated {
            self.invalidate_display();
        }
        Ok(())
    }

    /// Write the next contiguous dirty run.
    ///
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub fn flush_next(&mut self, screen: &Screen) -> Result<FlushState, Error<SPI::Error>> {
        self.prepare_flush(screen)?;
        let Some((start, values)) = self.state.dirty_run(screen) else {
            self.state.scan_pos = 0;
            return Ok(FlushState::NoChange);
        };
        self.write_display_run_at(DisplayPosition::from_index(start as u16), values)?;
        Ok(self.state.finish_run(screen, start + values.len()))
    }

    /// Write up to `max_cells` dirty cells, including across multiple runs.
    ///
    /// A zero budget performs no SPI I/O. It returns [`FlushState::Partial`] if cells
    /// are dirty or configuration recovery is pending, or [`FlushState::NoChange`]
    /// if the screen is synchronized.
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub fn flush_chunk(
        &mut self,
        screen: &Screen,
        max_cells: usize,
    ) -> Result<FlushState, Error<SPI::Error>> {
        if max_cells == 0 {
            self.state.check_geometry(screen)?;
            return Ok(if self.is_synced(screen) {
                FlushState::NoChange
            } else {
                FlushState::Partial
            });
        }
        self.prepare_flush(screen)?;
        let mut remaining = max_cells;
        loop {
            let Some((start, values)) = self.state.dirty_run(screen) else {
                self.state.scan_pos = 0;
                return Ok(FlushState::NoChange);
            };
            let limit = if self.state.batch_display_writes {
                remaining.min(DISPLAY_BATCH_CELLS)
            } else {
                remaining
            };
            let written = values.len().min(limit);
            let (values, _) = values.split_at(written);
            self.write_display_run_at(DisplayPosition::from_index(start as u16), values)?;
            remaining -= written;
            let state = self.state.finish_run(screen, start + written);
            if state == FlushState::Complete || remaining == 0 {
                return Ok(state);
            }
        }
    }

    /// Write all dirty cells to the display.
    ///
    /// Returns [`ScreenError::GeometryMismatch`] if the screen geometry differs.
    pub fn flush(&mut self, screen: &Screen) -> Result<(), Error<SPI::Error>> {
        self.flush_chunk(screen, self.geometry().len() as usize)?;
        Ok(())
    }

    pub fn write_display_byte(
        &mut self,
        position: DisplayPosition,
        value: u8,
    ) -> Result<(), Error<SPI::Error>> {
        check_display_range(self.geometry(), position.index(), 1)?;
        self.recover_pending_write()?;
        self.begin_display_write(position, 1);
        self.set_display_address(position.index())?;
        self.write_bytes(&[registers::DMDI, sanitize_display_byte(value)])?;
        self.state.commit_display_write(position, &[value]);
        Ok(())
    }

    pub fn write_display_run_at(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        let len = display_slice_len(values)?;
        check_display_range(self.geometry(), position.index(), len)?;
        if values.is_empty() {
            return Ok(());
        }
        if self.state.batch_display_writes {
            for (index, values) in values.chunks(DISPLAY_BATCH_CELLS).enumerate() {
                let address = position.index() + (index * DISPLAY_BATCH_CELLS) as u16;
                self.write_display_batch(DisplayPosition::from_index(address), values)?;
            }
            return Ok(());
        }
        if let [value] = values {
            return self.write_display_byte(position, *value);
        }

        self.recover_pending_write()?;
        self.begin_display_write(position, values.len());
        self.enable_display_auto_increment()?;
        self.set_display_address(position.index())?;
        for value in values {
            self.write_bytes(&[registers::DMDI, sanitize_display_byte(*value)])?;
        }
        self.write_end_string()?;
        self.restore_dmm()?;
        self.state.commit_display_write(position, values);
        Ok(())
    }

    fn write_display_batch(
        &mut self,
        position: DisplayPosition,
        values: &[u8],
    ) -> Result<(), Error<SPI::Error>> {
        if let [value] = values {
            return self.write_display_byte(position, *value);
        }

        let mut buffer = [registers::END_STRING; DISPLAY_BATCH_CELLS + 1];
        let payload = display_batch_payload(&mut buffer, values);
        self.recover_pending_write()?;
        self.begin_display_write(position, values.len());
        self.set_display_address(position.index())?;
        self.enable_display_auto_increment()?;
        self.write_bytes(payload)?;
        self.restore_dmm()?;
        self.state.commit_display_write(position, values);
        Ok(())
    }

    pub fn write_char(&mut self, x: u8, y: u8, value: u8) -> Result<(), Error<SPI::Error>> {
        let position = self.position(x, y)?;
        self.write_display_byte(position, value)
    }

    pub fn write_text(&mut self, x: u8, y: u8, values: &[u8]) -> Result<(), Error<SPI::Error>> {
        let position = write_text_position(self.state.runtime.geometry, x, y, values)?;
        self.write_display_run_at(position, values)
    }

    pub fn clear_row(&mut self, y: u8) -> Result<(), Error<SPI::Error>> {
        let state = self.state.runtime;
        let position = display_position(state.geometry, 0, y)?;
        let spaces = [b' '; 30];
        self.write_display_run_at(position, &spaces)
    }

    fn set_display_address(&mut self, position: u16) -> Result<(), Error<SPI::Error>> {
        let [high, low] = position.to_be_bytes();
        self.write_bytes(&[registers::DMAH, high])?;
        self.write_bytes(&[registers::DMAL, low])
    }

    fn enable_display_auto_increment(&mut self) -> Result<(), Error<SPI::Error>> {
        let dmm = self.state.runtime.dmm;
        // Record the restore before I/O so a failed write or dropped future can recover.
        self.pending_dmm_restore = Some(dmm);
        self.write_bytes(&[registers::DMM, dmm | registers::DMM_AUTO_INCREMENT])
    }

    fn restore_dmm(&mut self) -> Result<(), Error<SPI::Error>> {
        self.write_bytes(&[registers::DMM, self.state.runtime.dmm])?;
        self.pending_dmm_restore = None;
        Ok(())
    }
}

fn display_batch_payload<'a>(
    buffer: &'a mut [u8; DISPLAY_BATCH_CELLS + 1],
    values: &[u8],
) -> &'a [u8] {
    debug_assert!(
        values.len() <= DISPLAY_BATCH_CELLS,
        "display batch must leave room for its terminator"
    );
    let (payload, _) = buffer.split_at_mut(values.len() + 1);
    for (byte, value) in payload.iter_mut().zip(values.iter().copied()) {
        *byte = sanitize_display_byte(value);
    }
    payload
}

fn vm0_matches(device: DeviceType, observed: u8, expected: u8) -> bool {
    let mask = match device {
        DeviceType::Max7456 => MAX7456_VM0_MASK,
        DeviceType::At7456e => u8::MAX,
    };
    observed & mask == expected
}

fn vm0_value(config: Config, video_mode: VideoMode) -> u8 {
    let mut vm0 = match config.sync_source {
        SyncSource::Auto => 0,
        SyncSource::External => registers::VM0_SYNC_MODE_EXTERNAL,
        SyncSource::Internal => registers::VM0_SYNC_MODE_INTERNAL,
    };
    if config.osd_enabled {
        vm0 |= registers::VM0_OSD_ENABLE;
    }
    vm0 |= match video_mode {
        VideoMode::Pal => registers::VM0_VIDEO_MODE_PAL,
        VideoMode::Ntsc | VideoMode::Auto => registers::VM0_VIDEO_MODE_NTSC,
    };
    vm0
}

fn vm1_value(config: Config) -> u8 {
    let mut vm1 = registers::VM1_BLINK_TIME_1 | registers::VM1_BLINK_DUTY_75_25;
    if matches!(config.background_mode, BackgroundMode::Gray) {
        vm1 |= registers::VM1_BACKGROUND_MODE_GRAY;
    }
    vm1 | ((config.background_gray & 0x07) << 4)
}

fn dmm_value(config: Config) -> u8 {
    if config.invert {
        registers::DMM_INVERT_PIXEL_COLOR
    } else {
        0
    }
}

fn runtime_state_from_config(
    device_type: DeviceType,
    config: Config,
    video_mode: VideoMode,
) -> Result<RuntimeState, ConfigError> {
    let geometry = video_mode
        .geometry()
        .ok_or(ConfigError::unsupported(ConfigField::VideoMode))?;
    Ok(RuntimeState {
        device_type,
        video_mode,
        geometry,
        vm0: vm0_value(config, video_mode),
        vm1: vm1_value(config),
        dmm: dmm_value(config),
    })
}

fn row_end(geometry: ScreenGeometry, y: u8) -> u16 {
    (y as u16 + 1) * geometry.columns() as u16
}

fn write_text_position(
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

fn check_display_range(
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

fn brightness_register(black: u8, white: u8) -> u8 {
    (black << 2) | (3 - white)
}

fn brightness_writes(value: u8) -> impl Iterator<Item = (u8, u8)> {
    (registers::RB0..=registers::RB15).map(move |register| (register, value))
}

fn offset_writes(config: Config) -> [(u8, u8); 2] {
    [
        (registers::HOS, hos_from_offset(config.h_offset)),
        (registers::VOS, vos_from_offset(config.v_offset)),
    ]
}

fn hos_from_offset(offset: i8) -> u8 {
    (32 - i16::from(offset)).min(63) as u8
}

fn vos_from_offset(offset: i8) -> u8 {
    (16 - i16::from(offset)).min(31) as u8
}

fn display_slice_len(values: &[u8]) -> Result<u16, ScreenError> {
    u16::try_from(values.len()).map_err(|_err| ScreenError::input_too_long(values.len(), u16::MAX))
}

fn display_position(
    geometry: ScreenGeometry,
    x: u8,
    y: u8,
) -> Result<DisplayPosition, ScreenError> {
    geometry
        .index(x, y)
        .map(DisplayPosition::from_index)
        .ok_or_else(|| ScreenError::invalid_coordinate(x, y, geometry.columns(), geometry.rows()))
}

fn detected_video_mode(status: Status) -> Option<VideoMode> {
    if status.video_lost() {
        None
    } else if status.pal() {
        Some(VideoMode::Pal)
    } else {
        // Some compatible chips report no NTSC bit even with valid NTSC sync.
        Some(VideoMode::Ntsc)
    }
}

fn resolve_video_mode_blocking<SPI, State>(
    max7456: &mut Max7456Blocking<SPI, State>,
    requested: VideoMode,
) -> Result<VideoMode, Error<SPI::Error>>
where
    SPI: BlockingSpiDevice,
{
    match requested {
        VideoMode::Pal | VideoMode::Ntsc => Ok(requested),
        VideoMode::Auto => {
            Ok(detected_video_mode(max7456.read_status()?).unwrap_or(VideoMode::Pal))
        }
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

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use embedded_hal::delay::DelayNs as BlockingDelayNs;
    use embedded_hal_async::delay::DelayNs as AsyncDelayNs;
    use embedded_hal_mock::eh1::delay::CheckedDelay;
    use embedded_hal_mock::eh1::spi::Mock as SpiMock;
    use embedded_hal_mock::eh1::spi::Transaction as SpiTransaction;
    use std::vec;
    use std::vec::Vec;

    #[derive(Default)]
    struct NoopDelay;

    impl BlockingDelayNs for NoopDelay {
        fn delay_ns(&mut self, _ns: u32) {}
    }

    #[derive(Default)]
    struct AsyncNoopDelay;
    impl AsyncDelayNs for AsyncNoopDelay {
        async fn delay_ns(&mut self, _ns: u32) {}
    }

    #[test]
    fn test_basic_blocking() {
        let expectations: &[SpiTransaction<u8>] = &[];
        let spi = SpiMock::new(expectations);

        let driver = Max7456Blocking::new(spi);
        let mut spi = driver.release();
        spi.done();
    }
    #[futures_test::test]
    async fn test_basic_async() {
        let expectations: &[SpiTransaction<u8>] = &[];
        let spi = SpiMock::new(expectations);

        let driver = Max7456Async::new(spi);
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_invalid_config_blocking_returns_driver_without_io() {
        let config = Config {
            white_level: 4,
            ..test_config()
        };
        let driver = Max7456Blocking::new(SpiMock::new(&[]));
        let mut delay = CheckedDelay::new(&[]);

        let (driver, error) = driver.init(&mut delay, config).unwrap_err().into_parts();
        assert_eq!(
            error,
            Error::Config(ConfigError::out_of_range(ConfigField::WhiteLevel, 0, 3, 4))
        );
        driver.release().done();
        delay.done();
    }

    #[futures_test::test]
    async fn test_invalid_config_async_returns_driver_without_io() {
        let config = Config {
            h_offset: -33,
            ..test_config()
        };
        let driver = Max7456Async::new(SpiMock::new(&[]));
        let mut delay = CheckedDelay::new(&[]);

        let (driver, error) = driver
            .init(&mut delay, config)
            .await
            .unwrap_err()
            .into_parts();
        assert_eq!(
            error,
            Error::Config(ConfigError::out_of_range(
                ConfigField::HOffset,
                -32,
                31,
                -33
            ))
        );
        driver.release().done();
        delay.done();
    }

    #[test]
    fn test_init_at7456e_blocking() {
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let mut driver = driver.init(&mut delay, test_config()).unwrap();
        let state = driver.state();
        assert_eq!(state.device_type, DeviceType::At7456e);
        assert_eq!(state.video_mode, VideoMode::Pal);
        assert_eq!(state.geometry, VideoMode::Pal.geometry().unwrap());
        let status: Result<Status, Error<_>> = driver.read_status();
        assert!(status.unwrap().nvr_busy());
        let mut spi = driver.release();
        spi.done();
    }

    #[futures_test::test]
    async fn test_init_at7456e_async() {
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        let spi = SpiMock::new(&expectations);
        let driver = Max7456Async::new(spi);
        let mut delay = AsyncNoopDelay;
        let mut driver = driver.init(&mut delay, test_config()).await.unwrap();
        let state = driver.state();
        assert_eq!(state.device_type, DeviceType::At7456e);
        assert_eq!(state.geometry.len(), 480);
        let status: Result<Status, Error<_>> = driver.read_status().await;
        assert!(status.unwrap().nvr_busy());
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_init_max7456_blocking() {
        let expectations = init_success_expectations(0);
        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let driver = driver.init(&mut delay, test_config()).unwrap();
        let state = driver.state();
        assert_eq!(state.device_type, DeviceType::Max7456);
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_glyph_upload_waits_for_busy_and_restores_video_mode() {
        let mut expectations = init_success_expectations(0);
        let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
        let pixels = core::array::from_fn(|offset| 255 - offset as u8);
        push_read(
            &mut expectations,
            registers::DMM,
            registers::DMM_CLEAR_DISPLAY,
        );
        push_glyph_program(&mut expectations, vm0, 255, 0, &pixels);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, 0);
        push_write(&mut expectations, registers::VM0, vm0);
        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut NoopDelay, test_config())
            .unwrap();
        assert_eq!(
            driver.write_glyph(&mut NoopDelay, 256, &pixels),
            Err(Error::GlyphOutOfRange {
                index: 256,
                slots: 256
            })
        );
        assert_eq!(
            driver.write_glyphs(&mut NoopDelay, 255, &[pixels, pixels]),
            Err(Error::GlyphOutOfRange {
                index: 256,
                slots: 256
            })
        );
        driver.write_glyph(&mut NoopDelay, 255, &pixels).unwrap();
        driver.release().done();
    }

    #[test]
    fn test_glyph_batch_crosses_bank_boundary_with_one_overlay_disable() {
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
        let first = [0x55; GLYPH_BYTES];
        let second = [0xAA; GLYPH_BYTES];
        push_glyph_program(&mut expectations, vm0, 255, 0, &first);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, 0);
        push_glyph_data(&mut expectations, 0, registers::CMAL_CA8_BIT, &second);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, 0);
        push_write(&mut expectations, registers::VM0, vm0);

        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut NoopDelay, test_config())
            .unwrap();
        driver.write_glyphs(&mut NoopDelay, u16::MAX, &[]).unwrap();
        assert_eq!(
            driver.write_glyphs(&mut NoopDelay, 511, &[first, second]),
            Err(Error::GlyphOutOfRange {
                index: 512,
                slots: 512
            })
        );
        driver
            .write_glyphs(&mut NoopDelay, 255, &[first, second])
            .unwrap();
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_glyph_batch_recovers_after_cancellation_between_glyphs() {
        use core::future::Future;
        use core::future::pending;
        use core::pin::pin;
        use core::task::Context;
        use core::task::Waker;

        struct PauseWhileBusy;
        impl AsyncDelayNs for PauseWhileBusy {
            async fn delay_ns(&mut self, ns: u32) {
                if ns == 1_000_000 {
                    pending::<()>().await;
                }
            }
        }

        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
        let pixels = [0x55; GLYPH_BYTES];
        let glyphs = [pixels, [0xAA; GLYPH_BYTES]];
        push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
        push_glyph_program(&mut expectations, vm0, 1, 0x40, &pixels);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, 0);
        push_write(&mut expectations, registers::VM0, vm0);
        push_display_byte(&mut expectations, 0, b'A');
        let mut driver = Max7456Async::new(SpiMock::new(&expectations))
            .init(&mut AsyncNoopDelay, test_config())
            .await
            .unwrap();
        let screen = driver.screen();
        driver.flush(&screen).await.unwrap();
        let mut delay = PauseWhileBusy;
        {
            let mut upload = pin!(driver.write_glyphs(&mut delay, 257, &glyphs));
            let mut context = Context::from_waker(Waker::noop());
            assert!(upload.as_mut().poll(&mut context).is_pending());
        }

        assert_eq!(driver.write_char(0, 0, b'A').await, Err(Error::NvrBusy));
        assert!(driver.is_synced(&screen));
        driver.write_char(0, 0, b'A').await.unwrap();
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_clear_display_waits_for_hardware_before_returning() {
        let dmm = registers::DMM_INVERT_PIXEL_COLOR;
        let clear = dmm | registers::DMM_CLEAR_DISPLAY;
        let mut expectations = init_success_expectations(0);
        push_write(&mut expectations, registers::DMM, dmm);
        push_write(&mut expectations, registers::DMM, clear);
        push_read(&mut expectations, registers::DMM, clear);
        push_read(&mut expectations, registers::DMM, dmm);
        push_display_byte(&mut expectations, 0, b'A');

        let mut driver = Max7456Async::new(SpiMock::new(&expectations))
            .init(&mut AsyncNoopDelay, test_config())
            .await
            .unwrap();
        driver.set_invert(true).await.unwrap();
        driver.clear_display().await.unwrap();
        driver.write_char(0, 0, b'A').await.unwrap();
        driver.release().done();
    }

    #[test]
    fn test_display_write_waits_after_clear_display_timeout() {
        let clear = registers::DMM_CLEAR_DISPLAY;
        let mut expectations = init_success_expectations(0);
        push_write(&mut expectations, registers::DMM, clear);
        for _ in 0..DISPLAY_CLEAR_POLL_TRIES {
            push_read(&mut expectations, registers::DMM, clear);
        }
        push_read(&mut expectations, registers::DMM, clear);
        push_read(&mut expectations, registers::DMM, 0);
        push_display_run(&mut expectations, 0, b"AB");

        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut NoopDelay, test_config())
            .unwrap();
        assert_eq!(driver.clear_display(), Err(Error::DisplayClearTimeout));
        driver.write_text(0, 0, b"AB").unwrap();
        driver.release().done();
    }

    #[test]
    fn test_glyph_upload_display_clear_timeout() {
        let mut expectations = init_success_expectations(0);
        for _ in 0..GLYPH_NVR_POLL_TRIES {
            push_read(
                &mut expectations,
                registers::DMM,
                registers::DMM_CLEAR_DISPLAY,
            );
        }
        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut NoopDelay, test_config())
            .unwrap();
        let pixels = [0_u8; GLYPH_BYTES];
        assert_eq!(
            driver.write_glyph(&mut NoopDelay, 0, &pixels),
            Err(Error::DisplayClearTimeout)
        );
        driver.release().done();
    }

    #[test]
    fn test_glyph_batch_spi_error_restores_vm0() {
        #[derive(Debug)]
        struct FailCmdiWrite {
            spi: SpiMock<u8>,
            fail_next: bool,
        }

        impl embedded_hal::spi::ErrorType for FailCmdiWrite {
            type Error = embedded_hal::spi::ErrorKind;
        }

        impl BlockingSpiDevice for FailCmdiWrite {
            fn transaction(
                &mut self,
                operations: &mut [BlockingOperation<'_, u8>],
            ) -> Result<(), Self::Error> {
                if self.fail_next
                    && matches!(
                        operations,
                        [BlockingOperation::Write([registers::CMDI, 0xAA])]
                    )
                {
                    self.fail_next = false;
                    return Err(embedded_hal::spi::ErrorKind::Other);
                }
                BlockingSpiDevice::transaction(&mut self.spi, operations)
            }
        }

        let mut expectations = init_success_expectations(0);
        let vm0 = registers::VM0_VIDEO_MODE_PAL | registers::VM0_OSD_ENABLE;
        let first = [0x55; GLYPH_BYTES];
        let second = [0xAA; GLYPH_BYTES];
        push_glyph_program(&mut expectations, vm0, 0, 0, &first);
        push_read(&mut expectations, registers::STAT, 0);
        push_write(&mut expectations, registers::CMAH, 1);
        push_write(&mut expectations, registers::CMAL, 0);
        // CMDI write fails here; finish_glyph_write must still poll STAT and restore VM0.
        push_read(&mut expectations, registers::STAT, 0);
        push_write(&mut expectations, registers::VM0, vm0);

        let spi = FailCmdiWrite {
            spi: SpiMock::new(&expectations),
            fail_next: true,
        };
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, test_config())
            .unwrap();
        assert_eq!(
            driver.write_glyphs(&mut NoopDelay, 0, &[first, second]),
            Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
        );
        driver.release().spi.done();
    }

    #[test]
    fn test_init_auto_video_detects_ntsc_geometry() {
        let config = Config {
            video_mode: VideoMode::Auto,
            ..Config::default()
        };
        let expectations =
            init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, Some(0));
        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let driver = driver.init(&mut delay, config).unwrap();
        let state = driver.state();
        assert_eq!(state.video_mode, VideoMode::Ntsc);
        assert_eq!(state.geometry.rows(), 13);
        assert_eq!(state.geometry.len(), 390);
        let mut spi = driver.release();
        spi.done();
    }

    #[futures_test::test]
    async fn test_video_mode_follows_hot_plug_and_respects_fixed_mode() {
        let config = Config::auto();
        let mut expectations =
            init_success_expectations_with_config(0, config, Some(registers::STAT_LOS));
        let enabled = registers::VM0_OSD_ENABLE;
        let pal = registers::VM0_VIDEO_MODE_PAL | enabled;

        push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
        push_read(&mut expectations, registers::STAT, registers::STAT_NTSC);
        push_write(&mut expectations, registers::VM0, enabled);
        push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
        push_write(&mut expectations, registers::VM0, pal);
        push_read(&mut expectations, registers::STAT, registers::STAT_LOS);
        push_read(&mut expectations, registers::STAT, registers::STAT_NTSC);
        push_write(&mut expectations, registers::VM0, enabled);

        let mut driver = Max7456Async::new(SpiMock::new(&expectations))
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut screen = driver.screen();
        assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
        assert_eq!(
            driver.refresh_video_mode().await.unwrap(),
            Some(VideoMode::Ntsc)
        );
        assert_eq!(driver.geometry().rows(), 13);
        assert_eq!(
            driver.flush_chunk(&screen, 0).await,
            Err(Error::Screen(ScreenError::geometry_mismatch(
                driver.geometry(),
                screen.geometry()
            )))
        );
        screen.resize(driver.geometry());
        assert_eq!(
            driver.flush_chunk(&screen, 0).await.unwrap(),
            FlushState::Partial
        );
        assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
        assert_eq!(driver.state().video_mode, VideoMode::Ntsc);

        assert_eq!(
            driver.set_video_mode(VideoMode::Pal).await.unwrap(),
            Some(VideoMode::Pal)
        );
        assert_eq!(driver.refresh_video_mode().await.unwrap(), None);
        assert_eq!(driver.set_video_mode(VideoMode::Auto).await.unwrap(), None);
        assert_eq!(
            driver.refresh_video_mode().await.unwrap(),
            Some(VideoMode::Ntsc)
        );
        driver.release().done();
    }

    #[test]
    fn test_stall_recovery_reapplies_runtime_settings_and_forces_redraw() {
        let config = test_config();
        let mut expectations = init_success_expectations(0);
        let frame = [b' '; MAX_SCREEN_CELLS as usize];
        push_display_run(&mut expectations, 0, &frame);
        for register in registers::RB0..=registers::RB15 {
            push_write(&mut expectations, register, 4);
        }
        push_write(&mut expectations, registers::HOS, 29);
        push_write(&mut expectations, registers::VOS, 18);
        push_write(&mut expectations, registers::VM1, 0xe7);
        push_write(
            &mut expectations,
            registers::VM0,
            registers::VM0_VIDEO_MODE_PAL,
        );
        push_end_string(&mut expectations);
        push_read(
            &mut expectations,
            registers::VM0,
            registers::VM0_VIDEO_MODE_PAL,
        );
        push_end_string(&mut expectations);
        push_read(&mut expectations, registers::VM0, registers::VM0_RESET);
        push_read(&mut expectations, registers::VM0, registers::VM0_RESET);
        push_read(&mut expectations, registers::VM0, 0);
        push_read(&mut expectations, registers::OSDM, registers::OSDM_DEFAULT);
        push_read(
            &mut expectations,
            registers::DMM,
            registers::DMM_CLEAR_DISPLAY,
        );
        push_read(&mut expectations, registers::DMM, 0);
        push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        push_read(&mut expectations, registers::STAT, 0);

        let current = Config {
            black_level: 1,
            white_level: 3,
            h_offset: 3,
            v_offset: -2,
            background_mode: BackgroundMode::Gray,
            background_gray: 6,
            osd_enabled: false,
            ..config
        };
        push_config_registers(&mut expectations, current, VideoMode::Pal);
        push_display_run(&mut expectations, 0, &frame);

        let mut delay = NoopDelay;
        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut delay, config)
            .unwrap();
        let screen = driver.screen();
        driver.flush(&screen).unwrap();
        assert!(matches!(driver.set_brightness(4, 0), Err(Error::Config(_))));
        assert!(matches!(driver.set_offsets(0, 16), Err(Error::Config(_))));
        assert!(matches!(
            driver.set_background(BackgroundMode::Gray, 8),
            Err(Error::Config(_))
        ));
        driver.set_brightness(1, 3).unwrap();
        driver.set_offsets(3, -2).unwrap();
        driver.set_background(BackgroundMode::Gray, 6).unwrap();
        driver.set_osd_enabled(false).unwrap();
        assert!(!driver.reinit_if_stalled(&mut delay).unwrap());
        assert!(driver.is_synced(&screen));
        assert!(driver.reinit_if_stalled(&mut delay).unwrap());
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();
        assert!(driver.is_synced(&screen));
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_stall_checks_offsets_when_vm0_and_brightness_match_reset_defaults() {
        let config = Config::ntsc()
            .with_osd_enabled(false)
            .with_offsets(3, -2)
            .unwrap();
        let mut expectations = init_success_expectations_with_config(0, config, None);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_AUTO_INCREMENT,
        );
        push_end_string(&mut expectations);
        push_read(&mut expectations, registers::VM0, 0x80);
        push_read(&mut expectations, registers::RB0, 0x01);
        push_read(&mut expectations, registers::VM1, 0x47);
        push_read(&mut expectations, registers::DMM, 0);
        push_read(&mut expectations, registers::HOS, 29);
        push_read(&mut expectations, registers::VOS, 18);

        push_end_string(&mut expectations);
        push_read(&mut expectations, registers::VM0, 0x80);
        push_read(&mut expectations, registers::RB0, 0x01);
        push_read(&mut expectations, registers::VM1, 0x47);
        push_read(&mut expectations, registers::DMM, 0);
        push_read(&mut expectations, registers::HOS, 32);
        push_read(&mut expectations, registers::VM0, 0);
        push_read(&mut expectations, registers::OSDM, registers::OSDM_DEFAULT);
        push_read(&mut expectations, registers::DMM, 0);
        push_read(&mut expectations, registers::STAT, 0);
        push_config_registers(&mut expectations, config, VideoMode::Ntsc);

        let mut delay = NoopDelay;
        let mut blocking = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut delay, config)
            .unwrap();
        blocking
            .raw_write_register(registers::DMM, registers::DMM_AUTO_INCREMENT)
            .unwrap();
        assert!(!blocking.reinit_if_stalled(&mut delay).unwrap());
        assert!(blocking.reinit_if_stalled(&mut delay).unwrap());
        blocking.release().done();

        let mut delay = AsyncNoopDelay;
        let mut asynchronous = Max7456Async::new(SpiMock::new(&expectations))
            .init(&mut delay, config)
            .await
            .unwrap();
        asynchronous
            .raw_write_register(registers::DMM, registers::DMM_AUTO_INCREMENT)
            .await
            .unwrap();
        assert!(!asynchronous.reinit_if_stalled(&mut delay).await.unwrap());
        assert!(asynchronous.reinit_if_stalled(&mut delay).await.unwrap());
        asynchronous.release().done();
    }

    #[test]
    fn test_flush_restores_partial_runtime_write_without_redrawing() {
        #[derive(Debug)]
        struct FailVerticalOffset(SpiMock<u8>);

        impl embedded_hal::spi::ErrorType for FailVerticalOffset {
            type Error = embedded_hal::spi::ErrorKind;
        }

        impl BlockingSpiDevice for FailVerticalOffset {
            fn transaction(
                &mut self,
                operations: &mut [BlockingOperation<'_, u8>],
            ) -> Result<(), Self::Error> {
                if matches!(operations, [BlockingOperation::Write([registers::VOS, 15])]) {
                    return Err(embedded_hal::spi::ErrorKind::Other);
                }
                BlockingSpiDevice::transaction(&mut self.0, operations)
            }
        }

        let config = test_config();
        let mut expectations = init_success_expectations(0);
        push_display_run(&mut expectations, 0, &[b' '; MAX_SCREEN_CELLS as usize]);
        push_write(&mut expectations, registers::HOS, 31);
        push_config_registers(&mut expectations, config, VideoMode::Pal);
        let mut driver = Max7456Blocking::new(FailVerticalOffset(SpiMock::new(&expectations)))
            .init(&mut NoopDelay, config)
            .unwrap();
        let screen = driver.screen();
        driver.flush(&screen).unwrap();

        assert_eq!(
            driver.set_offsets(1, 1),
            Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
        );
        assert_eq!(driver.flush_chunk(&screen, 0).unwrap(), FlushState::Partial);
        assert!(!driver.is_synced(&screen));
        assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::NoChange);
        assert!(driver.is_synced(&screen));
        driver.release().0.done();
    }

    #[test]
    fn test_init_not_found_blocking() {
        let expectations: &[SpiTransaction<u8>] = &[
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::END_STRING]),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
            SpiTransaction::read(0x00),
            SpiTransaction::transaction_end(),
        ];
        let spi = SpiMock::new(expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let init_err = driver.init(&mut delay, test_config()).err().unwrap();
        assert!(matches!(init_err.error, Error::NotFound { osdm: 0x00 }));
        let mut spi = init_err.driver.release();
        spi.done();
    }

    #[futures_test::test]
    async fn test_init_not_found_async() {
        let expectations: &[SpiTransaction<u8>] = &[
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::END_STRING]),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
            SpiTransaction::read(0x00),
            SpiTransaction::transaction_end(),
        ];
        let spi = SpiMock::new(expectations);
        let driver = Max7456Async::new(spi);
        let mut delay = AsyncNoopDelay;
        let init_err = driver.init(&mut delay, test_config()).await.err().unwrap();
        assert!(matches!(init_err.error, Error::NotFound { osdm: 0x00 }));
        let mut spi = init_err.driver.release();
        spi.done();
    }

    #[test]
    fn test_init_nvr_busy_timeout_blocking() {
        let mut expectations = vec![
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::END_STRING]),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
            SpiTransaction::read(registers::OSDM_DEFAULT),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::VM0, 0]),
            SpiTransaction::transaction_end(),
        ];
        for _ in 0..NVR_BUSY_POLL_TRIES {
            push_read(&mut expectations, registers::STAT, registers::STAT_NVR_BUSY);
        }

        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let init_err = driver.init(&mut delay, test_config()).err().unwrap();
        assert!(matches!(init_err.error, Error::NvrBusyTimeout));
        let mut spi = init_err.driver.release();
        spi.done();
    }

    #[test]
    fn test_display_byte_writes_address_and_sanitized_data() {
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_write(&mut expectations, registers::DMAH, 0x01);
        push_write(&mut expectations, registers::DMAL, 0xdf);
        push_write(&mut expectations, registers::DMDI, b' ');

        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let mut driver = driver.init(&mut delay, test_config()).unwrap();
        driver.write_char(29, 15, registers::END_STRING).unwrap();
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_display_run_uses_auto_increment_and_restores_dmm() {
        let config = Config {
            invert: true,
            ..test_config()
        };
        let mut expectations =
            init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_INVERT_PIXEL_COLOR | registers::DMM_AUTO_INCREMENT,
        );
        push_write(&mut expectations, registers::DMAH, 0x00);
        push_write(&mut expectations, registers::DMAL, 0x00);
        push_write(&mut expectations, registers::DMDI, b'A');
        push_write(&mut expectations, registers::DMDI, b' ');
        push_write(&mut expectations, registers::DMDI, b'C');
        expectations.push(SpiTransaction::transaction_start());
        expectations.push(SpiTransaction::write_vec(vec![registers::END_STRING]));
        expectations.push(SpiTransaction::transaction_end());
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_INVERT_PIXEL_COLOR,
        );

        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let mut driver = driver.init(&mut delay, config).unwrap();
        driver
            .write_text(0, 0, &[b'A', registers::END_STRING, b'C'])
            .unwrap();
        assert_eq!(driver.state().dmm, registers::DMM_INVERT_PIXEL_COLOR);
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_display_write_bounds_after_init() {
        let expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let spi = SpiMock::new(&expectations);
        let driver = Max7456Blocking::new(spi);
        let mut delay = NoopDelay;
        let mut driver = driver.init(&mut delay, test_config()).unwrap();
        let err = driver.write_char(30, 0, b'A').err().unwrap();
        assert_eq!(
            err,
            Error::Screen(ScreenError::invalid_coordinate(30, 0, 30, 16))
        );
        assert_eq!(
            driver.write_text(29, 0, b"AB"),
            Err(Error::Screen(ScreenError::out_of_bounds(29, 30)))
        );
        let oversized = vec![b'A'; usize::from(u16::MAX) + 1];
        assert_eq!(
            driver.write_text(0, 0, &oversized),
            Err(Error::Screen(ScreenError::input_too_long(
                oversized.len(),
                u16::MAX
            )))
        );
        let mut spi = driver.release();
        spi.done();
    }

    #[test]
    fn test_flush_next_blocking_flushes_incrementally() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
        push_display_run(&mut expectations, 0, &spaces);
        push_display_run(&mut expectations, 0, b"AB");
        push_display_byte(&mut expectations, 10, b'X');

        let spi = SpiMock::new(&expectations);
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, config)
            .unwrap();
        let mut screen = driver.screen();
        driver.flush(&screen).unwrap();
        screen.write_bytes(0, 0, b"AB").unwrap();
        screen.write_byte(10, 0, b'X').unwrap();

        assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Partial);
        assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Complete);
        assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::NoChange);
        assert!(driver.is_synced(&screen));
        driver.release().done();
    }

    #[test]
    fn test_flush_blocking_redraws_after_direct_write() {
        let config = Config {
            video_mode: VideoMode::Ntsc,
            ..test_config()
        };
        let mut expectations =
            init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
        let mut redraw = vec![b'A', 0];
        redraw.resize(config.video_mode.geometry().unwrap().len() as usize, b' ');
        push_display_run(&mut expectations, 0, &redraw);
        push_display_byte(&mut expectations, 0, b'Q');
        push_display_byte(&mut expectations, 0, b'A');

        let spi = SpiMock::new(&expectations);
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, config)
            .unwrap();
        let mut screen = Screen::new(VideoMode::Pal.geometry().unwrap());
        screen.write_bytes(0, 0, &[b'A', 0]).unwrap();
        let mismatch = Error::Screen(ScreenError::GeometryMismatch {
            expected: driver.geometry(),
            got: screen.geometry(),
        });
        assert!(!driver.is_synced(&screen));
        assert_eq!(driver.flush(&screen), Err(mismatch));
        assert_eq!(driver.flush_next(&screen), Err(mismatch));
        assert_eq!(driver.flush_chunk(&screen, 0), Err(mismatch));
        screen.resize(driver.geometry());
        driver.flush(&screen).unwrap();
        assert!(driver.is_synced(&screen));

        driver.write_char(0, 0, b'Q').unwrap();
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();
        assert!(driver.is_synced(&screen));
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_flush_next_async_flushes_incrementally() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
        push_display_run(&mut expectations, 0, &spaces);
        push_display_run(&mut expectations, 0, b"AB");
        push_display_byte(&mut expectations, 10, b'X');

        let spi = SpiMock::new(&expectations);
        let mut driver = Max7456Async::new(spi)
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut screen = driver.screen();
        driver.flush(&screen).await.unwrap();
        screen.write_bytes(0, 0, b"AB").unwrap();
        screen.write_byte(10, 0, b'X').unwrap();

        assert_eq!(
            driver.flush_next(&screen).await.unwrap(),
            FlushState::Partial
        );
        assert_eq!(
            driver.flush_next(&screen).await.unwrap(),
            FlushState::Complete
        );
        assert_eq!(
            driver.flush_next(&screen).await.unwrap(),
            FlushState::NoChange
        );
        assert!(driver.is_synced(&screen));
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_flush_async_tracks_direct_runs_and_switches_screens() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let mut initial = vec![b'A', 0];
        initial.resize(config.video_mode.geometry().unwrap().len() as usize, b' ');
        push_display_run(&mut expectations, 0, &initial);
        push_display_run(&mut expectations, 0, b"Q ");
        push_display_run(&mut expectations, 0, &[b'A', 0]);
        push_display_run(&mut expectations, 0, b"Q ");

        let mut driver = Max7456Async::new(SpiMock::new(&expectations))
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut first = driver.screen();
        first.write_bytes(0, 0, &[b'A', 0]).unwrap();
        let mut second = driver.screen();
        second.write_byte(0, 0, b'Q').unwrap();

        driver.flush(&first).await.unwrap();
        assert!(driver.is_synced(&first));

        driver.write_text(0, 0, &[b'Q', UNSYNCED]).await.unwrap();
        assert!(!driver.is_synced(&first));
        assert!(driver.is_synced(&second));
        driver.flush(&second).await.unwrap();

        driver.flush(&first).await.unwrap();
        assert!(driver.is_synced(&first));
        assert!(!driver.is_synced(&second));
        driver.flush(&second).await.unwrap();
        assert!(driver.is_synced(&second));
        driver.release().done();
    }

    #[test]
    fn test_clear_and_raw_access_invalidate_display_contents() {
        let config = test_config();
        let mut expectations = init_success_expectations(0);
        let mut frame = [b' '; MAX_SCREEN_CELLS as usize];
        *frame.first_mut().unwrap() = 0;
        push_display_run(&mut expectations, 0, &frame);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_CLEAR_DISPLAY,
        );
        push_read(&mut expectations, registers::DMM, 0);
        push_display_run(&mut expectations, 0, &frame);
        push_write(&mut expectations, registers::DMDI, b'X');
        push_display_run(&mut expectations, 0, &frame);
        push_display_run(&mut expectations, 0, &frame);
        push_display_run(&mut expectations, 0, &frame);
        push_write(&mut expectations, registers::VM0, registers::VM0_RESET);

        let mut driver = Max7456Blocking::new(SpiMock::new(&expectations))
            .init(&mut NoopDelay, config)
            .unwrap();
        let mut screen = driver.screen();
        screen.write_byte(0, 0, 0).unwrap();

        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();
        assert!(driver.is_synced(&screen));

        driver.clear_display().unwrap();
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();

        driver.raw_write_register(registers::DMDI, b'X').unwrap();
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();

        driver.invalidate_display();
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();

        let _spi = driver.bus();
        assert!(!driver.is_synced(&screen));
        driver.flush(&screen).unwrap();

        driver
            .raw_write_register(registers::VM0, registers::VM0_RESET)
            .unwrap();
        assert!(!driver.is_synced(&screen));
        driver.release().done();
    }

    #[futures_test::test]
    async fn test_flush_chunk_async_bounds_redraw_and_fragmented_runs() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let spaces = [b' '; 64];
        for start in (0..448).step_by(64) {
            push_display_run(&mut expectations, start, &spaces);
        }
        push_display_run(&mut expectations, 448, &[b' '; 32]);
        push_display_byte(&mut expectations, 0, b'A');
        push_display_byte(&mut expectations, 10, b'B');
        push_display_byte(&mut expectations, 11, b'C');

        let spi = SpiMock::new(&expectations);
        let mut driver = Max7456Async::new(spi)
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut screen = driver.screen();

        assert_eq!(
            driver.flush_chunk(&screen, 0).await.unwrap(),
            FlushState::Partial
        );
        for _ in 0..7 {
            assert_eq!(
                driver.flush_chunk(&screen, 64).await.unwrap(),
                FlushState::Partial
            );
        }
        assert_eq!(
            driver.flush_chunk(&screen, 64).await.unwrap(),
            FlushState::Complete
        );
        assert_eq!(
            driver.flush_chunk(&screen, 0).await.unwrap(),
            FlushState::NoChange
        );

        screen.write_byte(0, 0, b'A').unwrap();
        screen.write_bytes(10, 0, b"BC").unwrap();
        assert_eq!(
            driver.flush_chunk(&screen, 2).await.unwrap(),
            FlushState::Partial
        );
        assert_eq!(
            driver.flush_chunk(&screen, 2).await.unwrap(),
            FlushState::Complete
        );
        assert!(driver.is_synced(&screen));
        driver.release().done();
    }

    #[test]
    fn test_flush_chunk_blocking_retries_only_uncommitted_cells() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        let spaces = vec![b' '; config.video_mode.geometry().unwrap().len() as usize];
        push_display_run(&mut expectations, 0, &spaces);
        push_display_byte(&mut expectations, 0, b'A');
        push_display_address(&mut expectations, 10);
        push_display_byte(&mut expectations, 10, b' ');

        let spi = FailDisplayWrite {
            spi: SpiMock::new(&expectations),
            fail_next_x: true,
        };
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, config)
            .unwrap();
        let mut screen = driver.screen();
        driver.flush(&screen).unwrap();
        screen.write_byte(0, 0, b'A').unwrap();
        screen.write_byte(10, 0, b'X').unwrap();

        assert_eq!(
            driver.flush_chunk(&screen, 2),
            Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
        );
        // Even if drawing reverts the failed cell, its hardware contents are unknown.
        screen.write_byte(10, 0, b' ').unwrap();
        assert!(!driver.is_synced(&screen));
        assert_eq!(
            driver.flush_chunk(&screen, 2).unwrap(),
            FlushState::Complete
        );
        assert!(driver.is_synced(&screen));
        driver.release().spi.done();
    }

    #[derive(Debug)]
    struct FailDisplayWrite {
        spi: SpiMock<u8>,
        fail_next_x: bool,
    }

    impl embedded_hal::spi::ErrorType for FailDisplayWrite {
        type Error = embedded_hal::spi::ErrorKind;
    }

    impl BlockingSpiDevice for FailDisplayWrite {
        fn transaction(
            &mut self,
            operations: &mut [BlockingOperation<'_, u8>],
        ) -> Result<(), Self::Error> {
            if self.fail_next_x
                && matches!(
                    operations,
                    [BlockingOperation::Write([registers::DMDI, b'X'])]
                )
            {
                self.fail_next_x = false;
                return Err(embedded_hal::spi::ErrorKind::Other);
            }
            BlockingSpiDevice::transaction(&mut self.spi, operations)
        }
    }

    #[test]
    fn test_batched_flush_keeps_completed_batch_on_spi_error() {
        let config = Config {
            invert: true,
            ..test_config()
        };
        let dmm = registers::DMM_INVERT_PIXEL_COLOR;
        let mut expectations =
            init_success_expectations_with_config(registers::CMAL_CA8_BIT, config, None);
        let mut start = 0;
        while start < 480 {
            let cells = usize::from((480_u16 - start).min(DISPLAY_BATCH_CELLS as u16));
            push_batch(&mut expectations, start, &vec![b' '; cells], dmm);
            start += cells as u16;
        }
        push_batch(&mut expectations, 240, &[b'A'; DISPLAY_BATCH_CELLS], dmm);
        push_batch_setup(&mut expectations, 304, dmm);
        push_end_string(&mut expectations);
        push_write(&mut expectations, registers::DMM, dmm);
        push_batch(&mut expectations, 304, b"XY", dmm);

        let spi = InterruptBatch {
            spi: SpiMock::new(&expectations),
            interrupt: true,
        };
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, config)
            .unwrap();
        assert!(!driver.display_write_batching());
        driver.set_display_write_batching(true);
        assert!(driver.display_write_batching());
        let mut screen = driver.screen();
        driver.flush(&screen).unwrap();
        for row in 8..10 {
            screen.write_bytes(0, row, &[b'A'; 30]).unwrap();
        }
        screen.write_bytes(0, 10, b"AAAAXY").unwrap();

        assert_eq!(
            driver.flush_chunk(&screen, 66),
            Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
        );
        assert!(!driver.is_synced(&screen));
        assert_eq!(driver.flush_next(&screen).unwrap(), FlushState::Complete);
        assert!(driver.is_synced(&screen));
        driver.release().spi.done();
    }

    #[futures_test::test]
    async fn test_batched_flush_recovers_after_cancellation() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Waker};

        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_display_run(&mut expectations, 0, &[b' '; 480]);
        push_batch_setup(&mut expectations, 10, 0);
        push_end_string(&mut expectations);
        push_write(&mut expectations, registers::DMM, 0);
        push_read(&mut expectations, registers::STAT, 0);
        push_batch(&mut expectations, 10, b"XY", 0);
        // Direct writes also split and sanitize each payload, including the address high byte.
        push_batch(&mut expectations, 255, &[b' '; DISPLAY_BATCH_CELLS], 0);
        push_display_byte(&mut expectations, 319, b'Z');

        let spi = InterruptBatch {
            spi: SpiMock::new(&expectations),
            interrupt: true,
        };
        let mut driver = Max7456Async::new(spi)
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut screen = driver.screen();
        driver.flush(&screen).await.unwrap();
        driver.set_display_write_batching(true);
        screen.write_bytes(10, 0, b"XY").unwrap();

        {
            let mut flush = pin!(driver.flush_chunk(&screen, 64));
            let mut context = Context::from_waker(Waker::noop());
            assert!(flush.as_mut().poll(&mut context).is_pending());
        }

        assert!(!driver.is_synced(&screen));
        driver.read_status().await.unwrap();
        assert_eq!(
            driver.flush_chunk(&screen, 64).await.unwrap(),
            FlushState::Complete
        );
        let mut values = vec![registers::END_STRING; DISPLAY_BATCH_CELLS];
        values.push(b'Z');
        let position = DisplayPosition::from_index(255);
        driver
            .write_display_run_at(position, &values)
            .await
            .unwrap();
        driver.release().spi.done();
    }

    #[test]
    fn test_default_display_run_recovers_after_spi_error() {
        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_AUTO_INCREMENT,
        );
        push_display_address(&mut expectations, 10);
        push_write(&mut expectations, registers::DMDI, b'A');
        push_end_string(&mut expectations);
        push_write(&mut expectations, registers::DMM, 0);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_INVERT_PIXEL_COLOR,
        );
        push_display_byte(&mut expectations, 10, b'Q');

        let spi = FailDisplayWrite {
            spi: SpiMock::new(&expectations),
            fail_next_x: true,
        };
        let mut driver = Max7456Blocking::new(spi)
            .init(&mut NoopDelay, config)
            .unwrap();
        assert_eq!(
            driver.write_text(10, 0, b"AX"),
            Err(Error::Spi(embedded_hal::spi::ErrorKind::Other))
        );
        driver.set_invert(true).unwrap();
        assert_eq!(driver.state().dmm, registers::DMM_INVERT_PIXEL_COLOR);
        driver.write_char(10, 0, b'Q').unwrap();
        driver.release().spi.done();
    }

    #[futures_test::test]
    async fn test_default_flush_recovers_after_cancellation() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Waker};

        let config = test_config();
        let mut expectations = init_success_expectations(registers::CMAL_CA8_BIT);
        push_display_run(&mut expectations, 0, &[b' '; 480]);
        push_write(
            &mut expectations,
            registers::DMM,
            registers::DMM_AUTO_INCREMENT,
        );
        push_display_address(&mut expectations, 10);
        push_write(&mut expectations, registers::DMDI, b'A');
        push_end_string(&mut expectations);
        push_write(&mut expectations, registers::DMM, 0);
        push_display_run(&mut expectations, 10, b"  ");

        let spi = InterruptBatch {
            spi: SpiMock::new(&expectations),
            interrupt: true,
        };
        let mut driver = Max7456Async::new(spi)
            .init(&mut AsyncNoopDelay, config)
            .await
            .unwrap();
        let mut screen = driver.screen();
        driver.flush(&screen).await.unwrap();
        screen.write_bytes(10, 0, b"AX").unwrap();

        {
            let mut flush = pin!(driver.flush_next(&screen));
            let mut context = Context::from_waker(Waker::noop());
            assert!(flush.as_mut().poll(&mut context).is_pending());
        }

        // The first byte reached the chip. Requesting the original frame still needs a write.
        screen.write_bytes(10, 0, b"  ").unwrap();
        assert!(!driver.is_synced(&screen));
        assert_eq!(
            driver.flush_next(&screen).await.unwrap(),
            FlushState::Complete
        );
        assert!(driver.is_synced(&screen));
        driver.release().spi.done();
    }

    #[derive(Debug)]
    struct InterruptBatch {
        spi: SpiMock<u8>,
        interrupt: bool,
    }

    impl embedded_hal::spi::ErrorType for InterruptBatch {
        type Error = embedded_hal::spi::ErrorKind;
    }

    impl BlockingSpiDevice for InterruptBatch {
        fn transaction(
            &mut self,
            operations: &mut [BlockingOperation<'_, u8>],
        ) -> Result<(), Self::Error> {
            if self.interrupt
                && matches!(
                    operations,
                    [BlockingOperation::Write([
                        b'X',
                        b'Y',
                        registers::END_STRING
                    ])]
                )
            {
                self.interrupt = false;
                return Err(embedded_hal::spi::ErrorKind::Other);
            }
            BlockingSpiDevice::transaction(&mut self.spi, operations)
        }
    }

    impl AsyncSpiDevice for InterruptBatch {
        async fn transaction(
            &mut self,
            operations: &mut [AsyncOperation<'_, u8>],
        ) -> Result<(), Self::Error> {
            if self.interrupt
                && matches!(
                    operations,
                    [AsyncOperation::Write([b'X', b'Y', registers::END_STRING])]
                        | [AsyncOperation::Write([registers::DMDI, b'X'])]
                )
            {
                self.interrupt = false;
                core::future::pending::<()>().await;
            }
            AsyncSpiDevice::transaction(&mut self.spi, operations).await
        }
    }

    fn push_batch_setup(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, dmm: u8) {
        push_display_address(expectations, index);
        push_write(
            expectations,
            registers::DMM,
            dmm | registers::DMM_AUTO_INCREMENT,
        );
    }

    fn push_batch(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, values: &[u8], dmm: u8) {
        push_batch_setup(expectations, index, dmm);
        let mut payload = values.to_vec();
        payload.push(registers::END_STRING);
        expectations.extend([
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(payload),
            SpiTransaction::transaction_end(),
        ]);
        push_write(expectations, registers::DMM, dmm);
    }

    fn push_end_string(expectations: &mut Vec<SpiTransaction<u8>>) {
        expectations.extend([
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::END_STRING]),
            SpiTransaction::transaction_end(),
        ]);
    }

    fn push_glyph_program(
        expectations: &mut Vec<SpiTransaction<u8>>,
        vm0: u8,
        character: u8,
        bank: u8,
        pixels: &[u8; GLYPH_BYTES],
    ) {
        push_read(expectations, registers::DMM, 0);
        push_read(expectations, registers::STAT, 0);
        push_read(expectations, registers::VM0, vm0);
        push_write(
            expectations,
            registers::VM0,
            vm0 & !registers::VM0_OSD_ENABLE,
        );
        push_read(expectations, registers::STAT, 0);
        push_glyph_data(expectations, character, bank, pixels);
    }

    fn push_glyph_data(
        expectations: &mut Vec<SpiTransaction<u8>>,
        character: u8,
        bank: u8,
        pixels: &[u8; GLYPH_BYTES],
    ) {
        push_write(expectations, registers::CMAH, character);
        for (offset, value) in pixels.iter().copied().enumerate() {
            push_write(expectations, registers::CMAL, bank | offset as u8);
            push_write(expectations, registers::CMDI, value);
        }
        push_write(expectations, registers::CMM, 0xa0);
    }

    fn push_display_run(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, values: &[u8]) {
        push_write(expectations, registers::DMM, registers::DMM_AUTO_INCREMENT);
        push_display_address(expectations, index);
        for value in values {
            push_write(expectations, registers::DMDI, *value);
        }
        push_end_string(expectations);
        push_write(expectations, registers::DMM, 0);
    }

    fn push_display_byte(expectations: &mut Vec<SpiTransaction<u8>>, index: u16, value: u8) {
        push_display_address(expectations, index);
        push_write(expectations, registers::DMDI, value);
    }

    fn push_display_address(expectations: &mut Vec<SpiTransaction<u8>>, index: u16) {
        let [high, low] = index.to_be_bytes();
        push_write(expectations, registers::DMAH, high);
        push_write(expectations, registers::DMAL, low);
    }

    fn test_config() -> Config {
        Config {
            video_mode: VideoMode::Pal,
            ..Config::default()
        }
    }

    fn push_write(expectations: &mut Vec<SpiTransaction<u8>>, register: u8, value: u8) {
        expectations.push(SpiTransaction::transaction_start());
        expectations.push(SpiTransaction::write_vec(vec![register, value]));
        expectations.push(SpiTransaction::transaction_end());
    }

    fn push_read(expectations: &mut Vec<SpiTransaction<u8>>, register: u8, value: u8) {
        expectations.push(SpiTransaction::transaction_start());
        expectations.push(SpiTransaction::write_vec(vec![register | registers::READ]));
        expectations.push(SpiTransaction::read(value));
        expectations.push(SpiTransaction::transaction_end());
    }

    fn init_success_expectations(cmal_readback: u8) -> Vec<SpiTransaction<u8>> {
        init_success_expectations_with_config(cmal_readback, test_config(), None)
    }

    fn init_success_expectations_with_config(
        cmal_readback: u8,
        config: Config,
        auto_video_stat: Option<u8>,
    ) -> Vec<SpiTransaction<u8>> {
        let mut expectations: Vec<SpiTransaction<u8>> = vec![
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::END_STRING]),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::OSDM | registers::READ]),
            SpiTransaction::read(0x1b),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::VM0, 0]),
            SpiTransaction::transaction_end(),
        ];

        push_read(&mut expectations, registers::STAT, 0x00);
        let detect_tries = if (cmal_readback & registers::CMAL_CA8_BIT) != 0 {
            1
        } else {
            3
        };
        for _ in 0..detect_tries {
            push_write(&mut expectations, registers::CMAL, registers::CMAL_CA8_BIT);
            push_read(&mut expectations, registers::CMAL, cmal_readback);
        }

        expectations.extend([
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::VM0, registers::VM0_RESET]),
            SpiTransaction::transaction_end(),
            SpiTransaction::transaction_start(),
            SpiTransaction::write_vec(vec![registers::VM0 | registers::READ]),
            SpiTransaction::read(0x00),
            SpiTransaction::transaction_end(),
        ]);

        if let Some(stat) = auto_video_stat {
            push_read(&mut expectations, registers::STAT, stat);
        }

        let resolved_mode = if let Some(stat) = auto_video_stat {
            detected_video_mode(Status::from_raw(stat)).unwrap_or(VideoMode::Pal)
        } else {
            config.video_mode
        };
        push_config_registers(&mut expectations, config, resolved_mode);
        expectations
    }

    fn push_config_registers(
        expectations: &mut Vec<SpiTransaction<u8>>,
        config: Config,
        resolved_mode: VideoMode,
    ) {
        push_write(
            expectations,
            registers::VM0,
            vm0_value(config, resolved_mode),
        );
        push_write(
            expectations,
            registers::HOS,
            hos_from_offset(config.h_offset),
        );
        push_write(
            expectations,
            registers::VOS,
            vos_from_offset(config.v_offset),
        );
        push_write(expectations, registers::VM1, vm1_value(config));
        push_write(expectations, registers::DMM, dmm_value(config));

        for register in registers::RB0..=registers::RB15 {
            let rb = brightness_register(config.black_level, config.white_level);
            push_write(expectations, register, rb);
        }
    }
}
