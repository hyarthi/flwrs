//! Opening a serial port in raw mode with its line settings, reads that time
//! out (so the reader can notice quiet gaps and stop), and writes.
//!
//! Unix (Linux, Android, macOS, the BSDs, illumos): termios through rustix, so
//! pseudo-terminals work too (tests use them). Windows: the serialport
//! crate. Elsewhere: refused.

use clap::ValueEnum;
use serde::Deserialize;
use std::io;
use std::time::Duration;

#[derive(ValueEnum, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Parity {
    #[default]
    #[value(name = "none")]
    None,
    #[value(name = "even")]
    Even,
    #[value(name = "odd")]
    Odd,
}

#[derive(ValueEnum, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FlowControl {
    #[default]
    #[value(name = "none")]
    None,
    /// RTS/CTS.
    #[value(name = "hardware")]
    Hardware,
    /// XON/XOFF.
    #[value(name = "software")]
    Software,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSettings {
    pub path: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: u8,
    pub flow_control: FlowControl,
}

/// An open port. `read` returns 0 when nothing came within the timeout.
pub trait Port: Send {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
    /// A second handle on the same port, so one thread can write while
    /// another waits in a read.
    fn try_clone(&self) -> io::Result<Box<dyn Port>>;
}

/// Opens the port; reads wait at most `timeout` (rounded up to 0.1 s on Unix).
pub fn open(settings: &LineSettings, timeout: Duration) -> io::Result<Box<dyn Port>> {
    #[cfg(unix)]
    {
        unix::open(settings, timeout).map(|p| Box::new(p) as Box<dyn Port>)
    }
    #[cfg(windows)]
    {
        windows::open(settings, timeout).map(|p| Box::new(p) as Box<dyn Port>)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (settings, timeout);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "serial ports aren't supported on this platform",
        ))
    }
}

#[cfg(unix)]
mod unix {
    use super::{FlowControl, LineSettings, Parity, Port};
    use rustix::fs::{Mode, OFlags};
    use rustix::termios::{
        ControlModes, InputModes, OptionalActions, QueueSelector, SpecialCodeIndex, tcflush,
        tcgetattr, tcsetattr,
    };
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::time::Duration;

    pub struct UnixPort(File);

    impl Port for UnixPort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                match self.0.read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => return other,
                }
            }
        }

        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.write_all(data)?;
            self.0.flush()
        }

        fn try_clone(&self) -> io::Result<Box<dyn Port>> {
            Ok(Box::new(UnixPort(self.0.try_clone()?)))
        }
    }

    pub fn open(s: &LineSettings, timeout: Duration) -> io::Result<UnixPort> {
        let file = File::from(rustix::fs::open(
            s.path.as_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let mut t = tcgetattr(&file)?;
        t.make_raw();
        // Any speed the system takes: on Linux and Android, one without a
        // `B…` constant is set through TCSETS2 / BOTHER; on the BSDs and
        // macOS the speed is the number itself. The driver has the last word.
        t.set_speed(s.baud)?;
        let c = &mut t.control_modes;
        c.remove(ControlModes::CSIZE | ControlModes::PARENB | ControlModes::PARODD);
        c.insert(ControlModes::CLOCAL | ControlModes::CREAD);
        c.insert(match s.data_bits {
            5 => ControlModes::CS5,
            6 => ControlModes::CS6,
            7 => ControlModes::CS7,
            _ => ControlModes::CS8,
        });
        match s.parity {
            Parity::None => {}
            Parity::Even => c.insert(ControlModes::PARENB),
            Parity::Odd => c.insert(ControlModes::PARENB | ControlModes::PARODD),
        }
        c.set(ControlModes::CSTOPB, s.stop_bits == 2);
        #[cfg(not(any(target_os = "aix", target_os = "nto", target_os = "redox")))]
        c.set(
            ControlModes::CRTSCTS,
            s.flow_control == FlowControl::Hardware,
        );
        #[cfg(any(target_os = "aix", target_os = "nto", target_os = "redox"))]
        if s.flow_control == FlowControl::Hardware {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "hardware flow control (RTS/CTS) isn't supported on this platform",
            ));
        }
        t.input_modes.set(
            InputModes::IXON | InputModes::IXOFF,
            s.flow_control == FlowControl::Software,
        );
        // Reads return what's there, or 0 after the timeout (in 0.1 s).
        let tenths = timeout.as_millis().div_ceil(100).clamp(1, 255) as u8;
        t.special_codes[SpecialCodeIndex::VMIN] = 0;
        t.special_codes[SpecialCodeIndex::VTIME] = tenths;
        tcsetattr(&file, OptionalActions::Now, &t).map_err(|e| {
            io::Error::new(
                io::Error::from(e).kind(),
                format!("setting the line ({} baud): {e}", s.baud),
            )
        })?;
        // A driver may round a speed to what its clock can divide down to.
        let set = tcgetattr(&file)?.output_speed();
        if set != s.baud {
            log::warn!(
                "{}: asked for {} baud, the driver set {set}",
                s.path,
                s.baud
            );
        }
        // What arrived before it was ours isn't ours.
        tcflush(&file, QueueSelector::IFlush)?;
        Ok(UnixPort(file))
    }
}

#[cfg(windows)]
mod windows {
    use super::{FlowControl, LineSettings, Parity, Port};
    use std::io::{self, Read, Write};
    use std::time::Duration;

    pub struct WinPort(Box<dyn serialport::SerialPort>);

    impl Port for WinPort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(0),
                other => other,
            }
        }

        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.write_all(data)?;
            self.0.flush()
        }

        fn try_clone(&self) -> io::Result<Box<dyn Port>> {
            Ok(Box::new(WinPort(
                self.0.try_clone().map_err(io::Error::from)?,
            )))
        }
    }

    pub fn open(s: &LineSettings, timeout: Duration) -> io::Result<WinPort> {
        let port = serialport::new(&s.path, s.baud)
            .data_bits(match s.data_bits {
                5 => serialport::DataBits::Five,
                6 => serialport::DataBits::Six,
                7 => serialport::DataBits::Seven,
                _ => serialport::DataBits::Eight,
            })
            .parity(match s.parity {
                Parity::None => serialport::Parity::None,
                Parity::Even => serialport::Parity::Even,
                Parity::Odd => serialport::Parity::Odd,
            })
            .stop_bits(if s.stop_bits == 2 {
                serialport::StopBits::Two
            } else {
                serialport::StopBits::One
            })
            .flow_control(match s.flow_control {
                FlowControl::None => serialport::FlowControl::None,
                FlowControl::Hardware => serialport::FlowControl::Hardware,
                FlowControl::Software => serialport::FlowControl::Software,
            })
            .timeout(timeout)
            .open()
            .map_err(io::Error::from)?;
        Ok(WinPort(port))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_raw_bytes_from_a_pty_and_times_out() {
        let pty = nix::pty::openpty(None, None).unwrap();
        let path = nix::unistd::ttyname(&pty.slave).unwrap();
        let settings = LineSettings {
            path: path.to_string_lossy().into(),
            baud: 9600,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: 1,
            flow_control: FlowControl::None,
        };
        let mut port = open(&settings, Duration::from_millis(100)).unwrap();
        let mut buf = [0u8; 64];
        let t0 = std::time::Instant::now();
        assert_eq!(port.read(&mut buf).unwrap(), 0);
        assert!(t0.elapsed() >= Duration::from_millis(50));
        // Control characters a cooked tty would eat or change come through.
        let bytes = [0x5A, 0x04, 0x0A, 0x0D, 0x03, 0x11, 0x13, 0x7F, 0x00];
        let mut master = std::fs::File::from(pty.master);
        master.write_all(&bytes).unwrap();
        let mut got = Vec::new();
        while got.len() < bytes.len() {
            let n = port.read(&mut buf).unwrap();
            assert!(n > 0, "timed out with {got:?}");
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, bytes);
    }

    /// Speeds without a `B…` constant (DMX's 250 000, an odd one) are set as
    /// they are; a pseudo-terminal takes any.
    #[test]
    fn sets_speeds_without_a_constant() {
        for baud in [250_000, 12_345, 4_000_000] {
            let pty = nix::pty::openpty(None, None).unwrap();
            let path = nix::unistd::ttyname(&pty.slave).unwrap();
            let settings = LineSettings {
                path: path.to_string_lossy().into(),
                baud,
                data_bits: 8,
                parity: Parity::None,
                stop_bits: 1,
                flow_control: FlowControl::None,
            };
            open(&settings, Duration::from_millis(100)).unwrap();
            let t = rustix::termios::tcgetattr(&pty.slave).unwrap();
            assert_eq!(t.output_speed(), baud);
        }
    }

    #[test]
    fn refuses_a_missing_port() {
        let settings = LineSettings {
            path: "/nonexistent/tty".into(),
            baud: 9600,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: 1,
            flow_control: FlowControl::None,
        };
        assert!(open(&settings, Duration::from_millis(100)).is_err());
    }
}
