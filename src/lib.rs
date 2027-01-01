//! `sntp_request` Tiny Rust library to request timestamp from [NTP servers](http://www.ntp.org) trough [SNTP protocol](https://tools.ietf.org/html/rfc4330).
//!
//! # Example
//!
//! The example below shows how to obtain precise timestamp from main NTP server:
//!
//! ```rust
//! use chrono::{Local, TimeZone};
//! use sntp_request::SntpRequest;
//!
//! let sntp = SntpRequest::new();
//! let timestamp = Local.timestamp_opt(sntp.get_unix_time().unwrap(), 0);
//! println!("{}", timestamp.unwrap());
//! ```

use std::cell::Cell;
use std::convert::TryInto;
use std::io::{self, Error, ErrorKind};
use std::mem;
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::Duration;

const SNTP_TIME_OFFSET: u32 = 2_208_988_800;

const SNTP_PACKET_SIZE: usize = 48;

#[inline]
fn read_be_u32(input: &[u8]) -> u32 {
    let (int_bytes, _) = input.split_at(mem::size_of::<u32>());
    u32::from_be_bytes(int_bytes.try_into().unwrap())
}

fn retry_timeouts<T>(
    mut attempts: u32,
    mut request: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(Duration),
) -> io::Result<T> {
    // Space out retries even with a short socket timeout (RFC 4330, section 10).
    let mut delay = Duration::from_secs(15);
    loop {
        match request() {
            Err(err)
                if attempts > 1
                    && matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                attempts -= 1;
                wait(delay);
                delay = (delay * 2).min(Duration::from_secs(3600));
            }
            result => return result,
        }
    }
}

/// Default public NTP address.
pub const POOL_NTP_ADDR: &str = "pool.ntp.org:123";

/// SNTP object which holds the socket handle to obtain timestamp from NTP servers.
pub struct SntpRequest {
    socket: UdpSocket,
    attempts: Cell<u32>,
    kiss_of_death: Cell<bool>,
}

/// SNTP timestamp.
pub struct SntpTimestamp {
    /// Seconds since era epoch.
    pub secs: u32,
    /// Fraction of second.
    pub frac: u32,
}

/// Specialized type for raw time result.
pub type SntpRawTimeResult = io::Result<SntpTimestamp>;

/// Specialized type for Unix time result.
pub type SntpUnixTimeResult = io::Result<i64>;

impl Default for SntpRequest {
    fn default() -> Self {
        Self::new()
    }
}

impl SntpRequest {
    /// Creates a new SNTP request object.
    pub fn new() -> SntpRequest {
        let sntp = SntpRequest {
            socket: UdpSocket::bind("0.0.0.0:0").unwrap(),
            attempts: Cell::new(1),
            kiss_of_death: Cell::new(false),
        };
        sntp.set_timeout(Duration::from_secs(5)).unwrap();
        sntp
    }

    #[inline]
    fn send_packet<A: ToSocketAddrs>(&self, addr: A, packet: &mut [u8]) -> io::Result<u32> {
        // LI (2 bit) - 3 (not in sync), VN (3 bit) - 4 (version),
        // mode (3 bit) - 3 (client)
        packet[0] = (3 << 6) | (4 << 3) | 3;
        match self.socket.send_to(packet, addr) {
            Ok(sent) => {
                if sent != SNTP_PACKET_SIZE {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Invalid SNTP packet size sent",
                    ));
                }
                Ok(sent as u32)
            }
            Err(error) => Err(error),
        }
    }

    #[inline]
    fn recv_packet(&self, packet: &mut [u8]) -> SntpRawTimeResult {
        match self.socket.recv_from(packet) {
            Ok((recv, _)) => {
                if recv != SNTP_PACKET_SIZE {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Invalid SNTP packet size received",
                    ));
                }
                let hdr = packet[0];
                let vn = (hdr & 0x38) >> 3;
                if vn != 4 {
                    return Err(Error::new(
                        ErrorKind::Other,
                        "Server returned wrong SNTP version {vn}, expected 4.",
                    ));
                }
                let mode = hdr & 0x7;
                if mode != 4 && mode != 5 {
                    return Err(Error::new(ErrorKind::Other, "Not a SNTP server reply"));
                }
                self.kiss_of_death.set(packet[1] == 0);
                let timestamp = SntpTimestamp {
                    secs: read_be_u32(&packet[40..44]),
                    frac: read_be_u32(&packet[44..48]),
                };
                Ok(timestamp)
            }
            Err(error) => Err(error),
        }
    }

    /// If server returns `true`, the user should not send requests to it.
    pub fn is_kiss_of_death(&self) -> bool {
        self.kiss_of_death.get()
    }

    /// Sets the inactivity time to the client get time out. If not specified, the client assumes 5 seconds as default.
    pub fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        let dur = Some(timeout);
        self.socket.set_write_timeout(dur)?;
        self.socket.set_read_timeout(dur)
    }

    /// Sets the maximum number of attempts per request, including the first.
    /// The default is one. Zero returns [`ErrorKind::InvalidInput`].
    ///
    /// Only `TimedOut` and `WouldBlock` errors are retried. The calling thread
    /// waits 15 seconds before the first retry, then twice as long each time,
    /// up to one hour.
    /// The [socket timeout](Self::set_timeout) applies to each attempt.
    pub fn set_attempts(&self, attempts: u32) -> io::Result<()> {
        if attempts == 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Attempts must be positive",
            ));
        }
        self.attempts.set(attempts);
        Ok(())
    }

    /// Obtains the raw time from a NTP server address.
    pub fn get_raw_time_by_addr<A: ToSocketAddrs>(&self, addr: A) -> SntpRawTimeResult {
        retry_timeouts(
            self.attempts.get(),
            || {
                let mut packet = [0u8; SNTP_PACKET_SIZE];
                self.send_packet(&addr, &mut packet)?;
                self.recv_packet(&mut packet)
            },
            std::thread::sleep,
        )
    }

    /// Obtains the [Unix time](https://en.wikipedia.org/wiki/Unix_time) from a NTP server address.
    pub fn get_unix_time_by_addr<A: ToSocketAddrs>(&self, addr: A) -> SntpUnixTimeResult {
        let raw_time = self.get_raw_time_by_addr(addr)?;
        let raw_secs = raw_time.secs;
        Ok((raw_secs - SNTP_TIME_OFFSET) as i64)
    }

    /// Obtains the raw time from [`POOL_NTP_ADDR`] using the configured [attempt limit](Self::set_attempts).
    pub fn get_raw_time(&self) -> SntpRawTimeResult {
        self.get_raw_time_by_addr(POOL_NTP_ADDR)
    }

    /// Obtains the [Unix time](https://en.wikipedia.org/wiki/Unix_time) from [`POOL_NTP_ADDR`]
    /// using the configured [attempt limit](Self::set_attempts).
    pub fn get_unix_time(&self) -> SntpUnixTimeResult {
        self.get_unix_time_by_addr(POOL_NTP_ADDR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempts_include_the_first_request() {
        let sntp = SntpRequest::new();
        assert_eq!(sntp.attempts.get(), 1);
        sntp.set_attempts(3).unwrap();
        assert_eq!(
            sntp.set_attempts(0).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(sntp.attempts.get(), 3);
    }

    #[test]
    fn retries_both_timeout_kinds_until_success() {
        let mut replies = [
            Err(ErrorKind::WouldBlock.into()),
            Err(ErrorKind::TimedOut.into()),
            Ok(42),
        ]
        .into_iter();
        let mut delays = Vec::new();
        let result = retry_timeouts(4, || replies.next().unwrap(), |d| delays.push(d));
        assert_eq!(result.unwrap(), 42);
        assert_eq!(delays, [Duration::from_secs(15), Duration::from_secs(30)]);
    }

    #[test]
    fn returns_the_last_timeout_without_waiting_again() {
        let mut calls = 0;
        let mut waits = 0;
        let result = retry_timeouts(
            2,
            || {
                calls += 1;
                Err::<(), _>(Error::new(ErrorKind::TimedOut, calls.to_string()))
            },
            |_| waits += 1,
        );
        assert_eq!(result.unwrap_err().to_string(), "2");
        assert_eq!(waits, 1);
    }

    #[test]
    fn invalid_replies_are_not_retried() {
        let result = retry_timeouts(
            3,
            || Err::<(), _>(ErrorKind::InvalidData.into()),
            |_| panic!("unexpected retry"),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }
}
