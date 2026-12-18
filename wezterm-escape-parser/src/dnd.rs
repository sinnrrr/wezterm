use crate::allocate::*;
use crate::{Result, bail, ensure};
use core::fmt::{Display, Formatter, Result as FmtResult};
use core::str::FromStr;

const MAX_OSC_FIELDS: usize = 64;
const KINDS: &[u8] = b"AEMPRaekmopqr";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KittyDnd {
    pub kind: Option<char>,
    pub more: bool,
    pub id: u32,
    pub operation: u32,
    pub x: i32,
    pub y: i32,
    pub px: i32,
    pub py: i32,
    pub payload: Vec<u8>,
}

fn digits(value: &[u8]) -> Result<&str> {
    ensure!(
        !value.is_empty() && value.len() <= 10 && value.iter().all(u8::is_ascii_digit),
        "invalid number in OSC 72"
    );
    Ok(core::str::from_utf8(value)?)
}

fn parse_u32(value: &[u8]) -> Result<u32> {
    match u32::from_str(digits(value)?) {
        Ok(n) => Ok(n),
        Err(_) => bail!("OSC 72 value out of range"),
    }
}

fn parse_i32(value: &[u8]) -> Result<i32> {
    let (negative, rest) = match value.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, value),
    };
    let magnitude = match i64::from_str(digits(rest)?) {
        Ok(n) => n,
        Err(_) => bail!("OSC 72 value out of range"),
    };
    let signed = if negative { -magnitude } else { magnitude };
    match i32::try_from(signed) {
        Ok(n) => Ok(n),
        Err(_) => bail!("OSC 72 value out of range"),
    }
}

impl KittyDnd {
    pub fn parse(fields: &[&[u8]]) -> Result<Self> {
        ensure!(
            fields.len() + 1 < MAX_OSC_FIELDS,
            "OSC 72 may have been truncated"
        );
        let mut dnd = Self::default();
        let Some((metadata, payload)) = fields.split_first() else {
            bail!("OSC 72 is missing metadata");
        };
        if !metadata.is_empty() {
            for item in metadata.split(|&b| b == b':') {
                let Some(eq) = item.iter().position(|&b| b == b'=') else {
                    bail!("OSC 72 key without value");
                };
                let (key, value) = (&item[..eq], &item[eq + 1..]);
                ensure!(!value.is_empty(), "OSC 72 empty value");
                match key {
                    b"t" => match value {
                        [b] if KINDS.contains(b) => dnd.kind = Some(*b as char),
                        _ => bail!("invalid OSC 72 type"),
                    },
                    b"m" => match value {
                        b"0" => dnd.more = false,
                        b"1" => dnd.more = true,
                        _ => bail!("invalid OSC 72 m value"),
                    },
                    b"i" => dnd.id = parse_u32(value)?,
                    b"o" => dnd.operation = parse_u32(value)?,
                    b"x" => dnd.x = parse_i32(value)?,
                    b"y" => dnd.y = parse_i32(value)?,
                    b"X" => dnd.px = parse_i32(value)?,
                    b"Y" => dnd.py = parse_i32(value)?,
                    _ => bail!("unknown OSC 72 key"),
                }
            }
        }
        for (idx, field) in payload.iter().enumerate() {
            if idx > 0 {
                dnd.payload.push(b';');
            }
            dnd.payload.extend_from_slice(field);
        }
        Ok(dnd)
    }
}

impl Display for KittyDnd {
    fn fmt(&self, f: &mut Formatter) -> FmtResult {
        write!(f, "72;")?;
        let mut sep = "";
        let mut item = |f: &mut Formatter, args: core::fmt::Arguments| -> FmtResult {
            f.write_str(sep)?;
            sep = ":";
            f.write_fmt(args)
        };
        if let Some(kind) = self.kind {
            item(f, format_args!("t={}", kind))?;
        }
        for (key, value) in [("x", self.x), ("y", self.y), ("X", self.px), ("Y", self.py)] {
            if value != 0 {
                item(f, format_args!("{}={}", key, value))?;
            }
        }
        for (key, value) in [("o", self.operation), ("i", self.id)] {
            if value != 0 {
                item(f, format_args!("{}={}", key, value))?;
            }
        }
        if self.more || !self.payload.is_empty() {
            item(f, format_args!("m={}", u8::from(self.more)))?;
        }
        if !self.payload.is_empty() {
            write!(f, ";{}", String::from_utf8_lossy(&self.payload))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use crate::allocate::*;
    use crate::osc::OperatingSystemCommand;

    fn parse(osc: &[&str]) -> OperatingSystemCommand {
        let fields: Vec<&[u8]> = osc.iter().map(|s| s.as_bytes()).collect();
        OperatingSystemCommand::parse(&fields)
    }

    #[test]
    fn kitty_dnd() {
        let valid: &[(&[&str], &str)] = &[
            (
                &["72", "t=r:x=1:m=0", "aGVsbG8K"],
                "\x1b]72;t=r:x=1:m=0;aGVsbG8K\x1b\\",
            ),
            (&["72", "t=r:x=1"], "\x1b]72;t=r:x=1\x1b\\"),
            (&["72", "t=m:x=-1:y=-1"], "\x1b]72;t=m:x=-1:y=-1\x1b\\"),
            (&["72", "m=1", "chunk"], "\x1b]72;m=1;chunk\x1b\\"),
            (
                &["72", "t=a:o=3:i=7:m=0", "a;b:c", "d"],
                "\x1b]72;t=a:o=3:i=7:m=0;a;b:c;d\x1b\\",
            ),
            (
                &["72", "t=m:x=2:y=3:X=40:Y=-50:o=1:i=9"],
                "\x1b]72;t=m:x=2:y=3:X=40:Y=-50:o=1:i=9\x1b\\",
            ),
            (&["72", ""], "\x1b]72;\x1b\\"),
        ];
        for (input, display) in valid {
            let parsed = parse(input);
            assert!(
                !matches!(parsed, OperatingSystemCommand::Unspecified(_)),
                "{input:?}"
            );
            assert_eq!(parsed.to_string(), *display, "{input:?}");
        }

        let malformed: &[&[&str]] = &[
            &["72"],
            &["72", "q=1"],
            &["72", "t=z"],
            &["72", "t=rr"],
            &["72", "t="],
            &["72", "m=2"],
            &["72", "i=4294967296"],
            &["72", "i=00000000001"],
            &["72", "x=2147483648"],
            &["72", "x=-2147483649"],
            &["72", "x"],
            &["72", "x=--1"],
            &["72", "x=+1"],
            &["72", "t=r:"],
            &["72", ":t=r"],
        ];
        for input in malformed {
            assert!(
                matches!(parse(input), OperatingSystemCommand::Unspecified(_)),
                "{input:?}"
            );
        }
    }
}
