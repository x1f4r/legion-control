//! The codes a connection is closed with and a stream is reset with.

use std::fmt;
use std::io;

/// Why a connection was closed or a stream was reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Code {
    /// A connection nobody used any more.
    Idle = 1,
    /// The key may not come in. Said in the handshake, before any stream.
    NotAdmitted,
    /// The key was removed while it was connected.
    Removed,
    /// The node is ending for an update or a restart.
    Restart,
    /// A connection that was given up because it seemed dead, or because its other side is a new
    /// process by now.
    Stale,
    /// The other side said something that is no Legion.
    Protocol,
    /// No room for one more stream of this kind.
    Busy,
    /// The stream broke: a network that went away, a process that ended, a sender that was dropped.
    Cut,
    /// The program at the near end is gone on purpose, so whatever hangs on the stream ends too.
    Cancelled,
    /// The far side does not know this kind of stream.
    Unsupported,
}

impl Code {
    /// Every code, in the order of their numbers.
    pub const ALL: [Code; 10] = [
        Code::Idle,
        Code::NotAdmitted,
        Code::Removed,
        Code::Restart,
        Code::Stale,
        Code::Protocol,
        Code::Busy,
        Code::Cut,
        Code::Cancelled,
        Code::Unsupported,
    ];

    /// The number on the wire.
    pub fn number(self) -> u32 {
        self as u32
    }

    /// The code with this number. A peer may send any, and one that is unknown means no more than
    /// that the stream ended.
    pub fn from_number(number: u64) -> Option<Code> {
        Code::ALL
            .into_iter()
            .find(|code| u64::from(code.number()) == number)
    }

    /// The code as logs write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Idle => "idle",
            Code::NotAdmitted => "not_admitted",
            Code::Removed => "removed",
            Code::Restart => "restart",
            Code::Stale => "stale",
            Code::Protocol => "protocol",
            Code::Busy => "busy",
            Code::Cut => "cut",
            Code::Cancelled => "cancelled",
            Code::Unsupported => "unsupported",
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a stream ended, when it did not end well. Wrapped in the [`io::Error`] that the halves of a
/// [`StreamIo`](crate::StreamIo) give; [`ended`] takes it out again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    /// Why.
    pub code: Code,
    /// Whether the whole connection ended, and not this stream alone.
    pub whole_connection: bool,
}

impl Ended {
    /// A reset of this one stream.
    pub fn stream(code: Code) -> Ended {
        Ended {
            code,
            whole_connection: false,
        }
    }

    /// The end of the connection below the stream.
    pub fn connection(code: Code) -> Ended {
        Ended {
            code,
            whole_connection: true,
        }
    }

    /// Whether the far side thereby says that it handed nothing of this stream on, so that the
    /// request may be made once more.
    ///
    /// Only a reset of the stream itself can say so, and a key that was never let in. A connection
    /// that closes, also for a restart, may have had a silent call running.
    pub fn nothing_ran(&self) -> bool {
        match self.code {
            Code::Restart | Code::Busy | Code::Unsupported => !self.whole_connection,
            Code::NotAdmitted => true,
            _ => false,
        }
    }
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = if self.whole_connection {
            "the connection to the other machine ended"
        } else {
            "the other machine ended the stream"
        };
        write!(f, "{what} ({})", self.code)
    }
}

impl std::error::Error for Ended {}

impl From<Ended> for io::Error {
    fn from(ended: Ended) -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, ended)
    }
}

/// How the stream behind this error ended, when that is why it failed.
pub fn ended(error: &io::Error) -> Option<&Ended> {
    error.get_ref()?.downcast_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_their_numbers() {
        for (index, code) in Code::ALL.into_iter().enumerate() {
            assert_eq!(code.number() as usize, index + 1);
            assert_eq!(Code::from_number(u64::from(code.number())), Some(code));
        }
        assert_eq!(Code::from_number(0), None);
        assert_eq!(Code::from_number(11), None);
        assert_eq!(Code::from_number(u64::MAX), None);
    }

    #[test]
    fn only_a_refusal_says_that_nothing_ran() {
        for code in Code::ALL {
            let reset = matches!(
                code,
                Code::Restart | Code::Busy | Code::Unsupported | Code::NotAdmitted
            );
            assert_eq!(Ended::stream(code).nothing_ran(), reset, "{code}");
            assert_eq!(
                Ended::connection(code).nothing_ran(),
                code == Code::NotAdmitted,
                "{code}"
            );
        }
    }

    #[test]
    fn an_end_survives_the_way_through_an_io_error() {
        let error = io::Error::from(Ended::stream(Code::Busy));
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Busy)));
        assert_eq!(ended(&io::Error::other("something else")), None);
        assert_eq!(ended(&io::ErrorKind::ConnectionReset.into()), None);
    }
}
