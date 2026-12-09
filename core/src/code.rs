//! IR code notation: `protocol:device[.subdevice]:function`, numbers in decimal.
//!
//! The notation of IR protocol databases (`nec1:4.251:8`, `rc6:0:12`). A [`Code`] is always valid:
//! its protocol is known and every field is within the protocol's range, so encoding it cannot
//! fail on its fields. The subdevice is stored resolved: `nec1:4:8` and `nec1:4.251:8` are the
//! same code, and formatting omits the subdevice when it is the protocol's default.

use core::fmt;
use core::str::FromStr;

/// The protocols the board encodes, by their names in the code notation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Nec1,
    Nec2,
    Necx1,
    Necx2,
    Rc5,
    Rc6,
    Sony12,
    Sony15,
    Sony20,
    Panasonic,
    Jvc,
    Rca,
    Rca38,
}

/// How a protocol treats the subdevice field.
#[derive(Clone, Copy)]
enum Subdevice {
    /// The protocol has no subdevice: writing one is an error.
    Absent,
    /// The code must give it.
    Required,
    /// Omitted, it is computed from the device.
    DefaultsTo(fn(u8) -> u8),
}

/// The fields of a protocol: the largest device and function, and its subdevice.
#[derive(Clone, Copy)]
struct Fields {
    device_max: u8,
    subdevice: Subdevice,
    function_max: u8,
}

const BYTES: Fields = Fields { device_max: 255, subdevice: Subdevice::Absent, function_max: 255 };

impl Protocol {
    pub const ALL: [Self; 13] = [
        Self::Nec1,
        Self::Nec2,
        Self::Necx1,
        Self::Necx2,
        Self::Rc5,
        Self::Rc6,
        Self::Sony12,
        Self::Sony15,
        Self::Sony20,
        Self::Panasonic,
        Self::Jvc,
        Self::Rca,
        Self::Rca38,
    ];

    /// The name in the code notation.
    pub fn name(self) -> &'static str {
        match self {
            Self::Nec1 => "nec1",
            Self::Nec2 => "nec2",
            Self::Necx1 => "necx1",
            Self::Necx2 => "necx2",
            Self::Rc5 => "rc5",
            Self::Rc6 => "rc6",
            Self::Sony12 => "sony12",
            Self::Sony15 => "sony15",
            Self::Sony20 => "sony20",
            Self::Panasonic => "panasonic",
            Self::Jvc => "jvc",
            Self::Rca => "rca",
            Self::Rca38 => "rca38",
        }
    }

    /// Whether the protocol carries a toggle bit, which the caller flips at every new key.
    pub fn has_toggle(self) -> bool {
        matches!(self, Self::Rc5 | Self::Rc6)
    }

    fn fields(self) -> Fields {
        match self {
            // NEC: the subdevice is the complement of the device unless given (the "S=255-D" of IRP).
            Self::Nec1 | Self::Nec2 => Fields { subdevice: Subdevice::DefaultsTo(|d| !d), ..BYTES },
            // NECx: the subdevice repeats the device unless given ("S=D").
            Self::Necx1 | Self::Necx2 => Fields { subdevice: Subdevice::DefaultsTo(|d| d), ..BYTES },
            Self::Rc5 => Fields { device_max: 31, function_max: 127, ..BYTES },
            Self::Sony12 => Fields { device_max: 31, function_max: 127, ..BYTES },
            Self::Sony15 => Fields { function_max: 127, ..BYTES },
            Self::Sony20 => Fields { device_max: 31, subdevice: Subdevice::Required, function_max: 127 },
            Self::Panasonic => Fields { subdevice: Subdevice::Required, ..BYTES },
            Self::Rca | Self::Rca38 => Fields { device_max: 15, ..BYTES },
            Self::Rc6 | Self::Jvc => BYTES,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Protocol {
    type Err = CodeError;

    /// Accepts the name in any case: databases write `NEC1` as often as `nec1`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL.into_iter().find(|p| p.name().eq_ignore_ascii_case(s)).ok_or(CodeError::UnknownProtocol)
    }
}

/// A field of a code, to say which one is wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Device,
    Subdevice,
    Function,
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Device => "device",
            Self::Subdevice => "subdevice",
            Self::Function => "function",
        })
    }
}

/// Why a code was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeError {
    /// Not of the form `protocol:device[.subdevice]:function`.
    Malformed,
    UnknownProtocol,
    NotANumber(Field),
    OutOfRange {
        field: Field,
        max: u8,
    },
    UnexpectedSubdevice(Protocol),
    MissingSubdevice(Protocol),
}

impl fmt::Display for CodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("expected protocol:device[.subdevice]:function"),
            Self::UnknownProtocol => {
                f.write_str("unknown protocol, expected one of ")?;
                for (i, p) in Protocol::ALL.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(p.name())?;
                }
                Ok(())
            }
            Self::NotANumber(field) => write!(f, "{field} is not a decimal number"),
            Self::OutOfRange { field, max } => write!(f, "{field} out of range 0..={max}"),
            Self::UnexpectedSubdevice(p) => write!(f, "{p} has no subdevice"),
            Self::MissingSubdevice(p) => write!(f, "{p} needs a subdevice"),
        }
    }
}

/// A valid IR code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    protocol: Protocol,
    device: u8,
    /// Resolved: `Some` exactly when the protocol has a subdevice.
    subdevice: Option<u8>,
    function: u8,
}

impl Code {
    /// Checks every field against the protocol and resolves an omitted subdevice.
    pub fn new(protocol: Protocol, device: u32, subdevice: Option<u32>, function: u32) -> Result<Self, CodeError> {
        let fields = protocol.fields();
        let device = in_range(Field::Device, device, fields.device_max)?;
        let function = in_range(Field::Function, function, fields.function_max)?;
        let subdevice = match (fields.subdevice, subdevice) {
            (Subdevice::Absent, None) => None,
            (Subdevice::Absent, Some(_)) => return Err(CodeError::UnexpectedSubdevice(protocol)),
            (Subdevice::Required, None) => return Err(CodeError::MissingSubdevice(protocol)),
            (Subdevice::DefaultsTo(default), None) => Some(default(device)),
            (_, Some(s)) => Some(in_range(Field::Subdevice, s, u8::MAX)?),
        };
        Ok(Self { protocol, device, subdevice, function })
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn device(&self) -> u8 {
        self.device
    }

    /// The subdevice, resolved; `None` for protocols that have none.
    pub fn subdevice(&self) -> Option<u8> {
        self.subdevice
    }

    pub fn function(&self) -> u8 {
        self.function
    }

    /// The subdevice the notation would leave out, if any.
    fn implied_subdevice(&self) -> Option<u8> {
        match self.protocol.fields().subdevice {
            Subdevice::DefaultsTo(default) => Some(default(self.device)),
            Subdevice::Absent | Subdevice::Required => None,
        }
    }
}

fn in_range(field: Field, value: u32, max: u8) -> Result<u8, CodeError> {
    u8::try_from(value).ok().filter(|&v| v <= max).ok_or(CodeError::OutOfRange { field, max })
}

/// Parses an unsigned decimal number: digits only, no sign, no spaces.
fn number(field: Field, text: &str) -> Result<u32, CodeError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CodeError::NotANumber(field));
    }
    // All digits: the only way to fail is a value past u32, which is out of range for every field.
    Ok(text.parse().unwrap_or(u32::MAX))
}

impl FromStr for Code {
    type Err = CodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.trim().split(':');
        let (Some(protocol), Some(address), Some(function), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(CodeError::Malformed);
        };
        let protocol: Protocol = protocol.parse()?;
        let (device, subdevice) = match address.split_once('.') {
            Some((d, s)) => (d, Some(s)),
            None => (address, None),
        };
        Self::new(
            protocol,
            number(Field::Device, device)?,
            subdevice.map(|s| number(Field::Subdevice, s)).transpose()?,
            number(Field::Function, function)?,
        )
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.protocol, self.device)?;
        if let Some(s) = self.subdevice.filter(|&s| Some(s) != self.implied_subdevice()) {
            write!(f, ".{s}")?;
        }
        write!(f, ":{}", self.function)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(text: &str) -> Code {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn parses_fields() {
        let c = code("necx2:7.7:104");
        assert_eq!((c.protocol(), c.device(), c.subdevice(), c.function()), (Protocol::Necx2, 7, Some(7), 104));
        let c = code("rc6:0:32");
        assert_eq!((c.protocol(), c.device(), c.subdevice(), c.function()), (Protocol::Rc6, 0, None, 32));
    }

    #[test]
    fn nec_subdevice_defaults_to_the_complement_of_the_device() {
        assert_eq!(code("nec1:64:10"), code("nec1:64.191:10"));
        assert_eq!(code("nec2:4:8").subdevice(), Some(251));
    }

    #[test]
    fn necx_subdevice_defaults_to_the_device() {
        assert_eq!(code("necx2:7:104"), code("necx2:7.7:104"));
        assert_eq!(code("necx1:7:104").subdevice(), Some(7));
    }

    #[test]
    fn formats_without_the_implied_subdevice() {
        for (text, canonical) in [
            ("nec1:4.251:8", "nec1:4:8"),
            ("nec1:0.191:21", "nec1:0.191:21"),
            ("necx2:7.7:104", "necx2:7:104"),
            ("panasonic:128.0:73", "panasonic:128.0:73"),
            ("sony20:1.10:5", "sony20:1.10:5"),
            ("RC6:0:32", "rc6:0:32"),
            (" rca38:15:45 ", "rca38:15:45"),
        ] {
            assert_eq!(code(text).to_string(), canonical);
            assert_eq!(code(canonical), code(text));
        }
    }

    #[test]
    fn every_protocol_round_trips() {
        for p in Protocol::ALL {
            let sub = matches!(p, Protocol::Sony20 | Protocol::Panasonic).then_some(3);
            let c = Code::new(p, 1, sub, 2).unwrap();
            assert_eq!(code(&c.to_string()), c, "{c}");
        }
    }

    #[test]
    fn refuses_malformed_codes() {
        for (text, error) in [
            ("", CodeError::Malformed),
            ("nec1:4", CodeError::Malformed),
            ("nec1:4:8:1", CodeError::Malformed),
            ("sony:1.0:5", CodeError::UnknownProtocol),
            ("nec1::8", CodeError::NotANumber(Field::Device)),
            ("nec1:4.:8", CodeError::NotANumber(Field::Subdevice)),
            ("nec1:4:+8", CodeError::NotANumber(Field::Function)),
            ("nec1:0x4:8", CodeError::NotANumber(Field::Device)),
            ("sony12:1.0:5", CodeError::UnexpectedSubdevice(Protocol::Sony12)),
            ("rca:15.0:45", CodeError::UnexpectedSubdevice(Protocol::Rca)),
            ("rc6:0.1:32", CodeError::UnexpectedSubdevice(Protocol::Rc6)),
            ("panasonic:128:73", CodeError::MissingSubdevice(Protocol::Panasonic)),
            ("sony20:1:5", CodeError::MissingSubdevice(Protocol::Sony20)),
        ] {
            assert_eq!(text.parse::<Code>(), Err(error), "{text:?}");
        }
    }

    #[test]
    fn refuses_fields_out_of_range() {
        let out = |field, max| Err(CodeError::OutOfRange { field, max });
        assert_eq!("necx2:7.7:256".parse::<Code>(), out(Field::Function, 255));
        assert_eq!("nec1:4.256:8".parse::<Code>(), out(Field::Subdevice, 255));
        assert_eq!("rc5:32:1".parse::<Code>(), out(Field::Device, 31));
        assert_eq!("rc5:31:128".parse::<Code>(), out(Field::Function, 127));
        assert_eq!("sony12:32:1".parse::<Code>(), out(Field::Device, 31));
        assert_eq!("sony15:255:128".parse::<Code>(), out(Field::Function, 127));
        assert_eq!("rca:16:45".parse::<Code>(), out(Field::Device, 15));
        assert_eq!("nec1:99999999999:8".parse::<Code>(), out(Field::Device, 255));
        assert!("rc5:31:127".parse::<Code>().is_ok());
    }

    #[test]
    fn error_messages() {
        assert_eq!(CodeError::OutOfRange { field: Field::Device, max: 31 }.to_string(), "device out of range 0..=31");
        assert_eq!(CodeError::MissingSubdevice(Protocol::Panasonic).to_string(), "panasonic needs a subdevice");
        assert!(CodeError::UnknownProtocol.to_string().ends_with("jvc, rca, rca38"));
    }
}
