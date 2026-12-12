# uf-max7456

[![CI](https://github.com/jettify/uf-max7456/actions/workflows/CI.yml/badge.svg)](https://github.com/jettify/uf-max7456/actions/workflows/CI.yml)
[![codecov](https://codecov.io/gh/jettify/uf-max7456/graph/badge.svg?token=XZK0JJQ9QN)](https://codecov.io/gh/jettify/uf-max7456)
[![crates.io](https://img.shields.io/crates/v/uf-max7456)](https://crates.io/crates/uf-max7456)
[![docs.rs](https://img.shields.io/docsrs/uf-max7456)](https://docs.rs/uf-max7456/latest/uf_max7456/)

`uf-max7456` is a platform-agnostic, `no_std` driver for the `MAX7456` and `AT7456E` single-channel monochrome on-screen display,
often found in betaflight/inav compatible flight controllers.

## Note
Originally developed for the `uflight` flight-controller project, but useful as a standalone driver.
Library is under active development and testing, API might change at any time.

## Supported Hardware

- [`MAX7456`](https://www.analog.com/media/en/technical-documentation/data-sheets/max7456.pdf)
- [`AT7456E`](https://www.mouser.com/pdfdocs/AT7546.pdf)

## Installation

```toml
[dependencies]
uf-max7456 = "0.1"
```

Enable `defmt` formatting support with:

```toml
[dependencies]
uf-max7456 = { version = "0.1", features = ["defmt"] }
```

## Usage

Use an async SPI device and delay from your board's HAL. The snippet uses
`embedded-hal-async = "1.0"` as a direct dependency. Run the same initialization
and screen update against a simulated device with `cargo run --example simple`.

```rust
use uf_max7456::Config;
use uf_max7456::Configured;
use uf_max7456::Max7456Async;

async fn init_osd<SPI, DELAY>(
    spi: SPI,
    delay: &mut DELAY,
) -> Result<Max7456Async<SPI, Configured>, uf_max7456::Error<SPI::Error>>
where
    SPI: embedded_hal_async::spi::SpiDevice,
    DELAY: embedded_hal_async::delay::DelayNs,
{
    let config = Config::auto().with_brightness(0, 2)?;
    let osd = Max7456Async::new(spi);
    let mut osd = osd.init(delay, config).await.map_err(|e| e.error)?;
    let mut screen = osd.screen();

    screen.write_bytes(0, 0, b"uf-max7456")?;
    screen.write_byte(screen.geometry().columns() - 1, 0, b'!')?;
    osd.flush(&screen).await?;

    Ok(osd)
}
```

The driver tracks what it last wrote to the display. Use `osd.is_synced(&screen)`
to check a frame or `osd.invalidate_display()` to force a redraw after an
out-of-band display change. If a screen has different geometry, call
`screen.resize(osd.geometry())` before flushing it.

## License

This project is licensed under `Apache-2.0`. See `LICENSE` for details.
