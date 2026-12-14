use super::DISPLAY_BATCH_CELLS;
use super::DeviceType;
use super::RuntimeState;
use super::Status;
use crate::config::BackgroundMode;
use crate::config::Config;
use crate::config::SyncSource;
use crate::config::VideoMode;
use crate::error::ConfigError;
use crate::error::ConfigField;
use crate::registers;
use crate::registers::sanitize_display_byte;

// VM0 bit 7 is reserved on MAX7456 and selects external composite sync on AT7456E.
const MAX7456_VM0_MASK: u8 = 0x7f;

#[derive(Debug, Clone, Copy)]
pub(super) struct ConfigRegisters {
    vm0: u8,
    vm1: u8,
    dmm: u8,
    offsets: [(u8, u8); 2],
    brightness: u8,
}

pub(super) struct RegisterCheck {
    pub(super) register: u8,
    expected: u8,
    mask: u8,
}

impl RegisterCheck {
    fn new(register: u8, expected: u8, mask: u8) -> Self {
        Self {
            register,
            expected,
            mask,
        }
    }

    pub(super) fn matches(&self, observed: u8) -> bool {
        observed & self.mask == self.expected
    }
}

impl ConfigRegisters {
    pub(super) fn new(config: Config, runtime: RuntimeState) -> Self {
        Self {
            vm0: runtime.vm0,
            vm1: runtime.vm1,
            dmm: runtime.dmm,
            offsets: offset_writes(config),
            brightness: brightness_register(config.black_level, config.white_level),
        }
    }

    pub(super) fn writes(self) -> impl Iterator<Item = (u8, u8)> {
        [(registers::VM0, self.vm0)]
            .into_iter()
            .chain(self.offsets)
            .chain([(registers::VM1, self.vm1), (registers::DMM, self.dmm)])
            .chain(brightness_writes(self.brightness))
    }

    pub(super) fn without_osd_enable(self) -> Self {
        Self {
            vm0: self.vm0 & !registers::VM0_OSD_ENABLE,
            ..self
        }
    }

    pub(super) fn vm0_matches(self, device: DeviceType, observed: u8) -> bool {
        let mask = match device {
            DeviceType::Max7456 => MAX7456_VM0_MASK,
            DeviceType::At7456e => u8::MAX,
        };
        observed & mask == self.vm0
    }

    pub(super) fn vm0_matches_state(
        self,
        device: DeviceType,
        observed: u8,
        glyph_pending: bool,
    ) -> bool {
        self.vm0_matches(device, observed)
            || (glyph_pending && self.without_osd_enable().vm0_matches(device, observed))
    }

    pub(super) fn needs_secondary_stall_checks(self, glyph_pending: bool) -> bool {
        // NTSC with the overlay disabled can have the same VM0 as a reset chip.
        self.vm0 == 0 || (glyph_pending && self.without_osd_enable().vm0 == 0)
    }

    pub(super) fn stall_checks(self) -> [RegisterCheck; 5] {
        let [(hos, horizontal), (vos, vertical)] = self.offsets;
        [
            RegisterCheck::new(registers::RB0, self.brightness, 0x0f),
            RegisterCheck::new(registers::VM1, self.vm1, 0xff),
            // Ignore reserved bits and the transient display clear command.
            RegisterCheck::new(
                registers::DMM,
                self.dmm,
                0x7f & !registers::DMM_CLEAR_DISPLAY_VERT,
            ),
            RegisterCheck::new(hos, horizontal, 0x3f),
            RegisterCheck::new(vos, vertical, 0x1f),
        ]
    }
}

pub(super) fn glyph_address(index: u16) -> (u8, u8) {
    let [low, high] = index.to_le_bytes();
    let bank = if high & 1 == 0 {
        0
    } else {
        registers::CMAL_CA8_BIT
    };
    (low, bank)
}

pub(super) fn display_batch_payload<'a>(
    buffer: &'a mut [u8; DISPLAY_BATCH_CELLS + 1],
    values: &[u8],
) -> &'a [u8] {
    debug_assert!(
        values.len() <= DISPLAY_BATCH_CELLS,
        "display batch must leave room for its terminator"
    );
    let (payload, _) = buffer.split_at_mut(values.len().saturating_add(1));
    for (byte, value) in payload.iter_mut().zip(values.iter().copied()) {
        *byte = sanitize_display_byte(value);
    }
    payload
}

pub(super) fn vm0_value(config: Config, video_mode: VideoMode) -> u8 {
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

pub(super) fn vm1_value(config: Config) -> u8 {
    let mut vm1 = registers::VM1_BLINK_TIME_1 | registers::VM1_BLINK_DUTY_75_25;
    if matches!(config.background_mode, BackgroundMode::Gray) {
        vm1 |= registers::VM1_BACKGROUND_MODE_GRAY;
    }
    vm1 | ((config.background_gray & 0x07) << 4)
}

pub(super) fn dmm_value(config: Config) -> u8 {
    if config.invert {
        registers::DMM_INVERT_PIXEL_COLOR
    } else {
        0
    }
}

pub(super) fn runtime_state_from_config(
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

pub(super) fn brightness_register(black: u8, white: u8) -> u8 {
    (black << 2) | (0b11 ^ white)
}

pub(super) fn brightness_writes(value: u8) -> impl Iterator<Item = (u8, u8)> {
    (registers::RB0..=registers::RB15).map(move |register| (register, value))
}

pub(super) fn offset_writes(config: Config) -> [(u8, u8); 2] {
    [
        (registers::HOS, hos_from_offset(config.h_offset)),
        (registers::VOS, vos_from_offset(config.v_offset)),
    ]
}

fn hos_from_offset(offset: i8) -> u8 {
    32_i8.saturating_sub(offset).clamp(0, 63).unsigned_abs()
}

fn vos_from_offset(offset: i8) -> u8 {
    16_i8.saturating_sub(offset).clamp(0, 31).unsigned_abs()
}

pub(super) fn detected_video_mode(status: Status) -> Option<VideoMode> {
    if status.video_lost() {
        None
    } else if status.pal() {
        Some(VideoMode::Pal)
    } else {
        // Some compatible chips report no NTSC bit even with valid NTSC sync.
        Some(VideoMode::Ntsc)
    }
}
