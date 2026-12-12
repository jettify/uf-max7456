use std::future::Future;
use std::pin::pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use embedded_hal::spi::ErrorKind;
use embedded_hal::spi::ErrorType;
use embedded_hal_async::spi::Operation;
use embedded_hal_async::spi::SpiDevice;
use embedded_hal_mock::eh1::delay::NoopDelay;
use uf_max7456::registers;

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
    osd.flush(&mut screen).await?;

    Ok(osd)
}

fn main() -> Result<(), String> {
    let mut delay = NoopDelay::new();
    let mut init = pin!(init_osd(SimulatedOsd, &mut delay));

    // The simulated SPI device and delay complete immediately.
    match init.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result.map(|_| ()).map_err(|error| format!("{error:?}")),
        Poll::Pending => Err("Simulated OSD initialization did not complete".into()),
    }
}

// Simulate the register reads needed to initialize an AT7456E with PAL input.
struct SimulatedOsd;

impl ErrorType for SimulatedOsd {
    type Error = ErrorKind;
}

impl SpiDevice for SimulatedOsd {
    async fn transaction(
        &mut self,
        operations: &mut [Operation<'_, u8>],
    ) -> Result<(), Self::Error> {
        const OSDM_READ: u8 = registers::OSDM | registers::READ;
        const CMAL_READ: u8 = registers::CMAL | registers::READ;
        const VM0_READ: u8 = registers::VM0 | registers::READ;

        match operations {
            [Operation::Write(_)] => Ok(()),
            [Operation::Write([address]), Operation::Read([value])] => {
                *value = match *address {
                    OSDM_READ => registers::OSDM_DEFAULT,
                    CMAL_READ => registers::CMAL_CA8_BIT,
                    VM0_READ => 0,
                    registers::STAT => registers::STAT_PAL,
                    _ => return Err(ErrorKind::Other),
                };
                Ok(())
            }
            _ => Err(ErrorKind::Other),
        }
    }
}
