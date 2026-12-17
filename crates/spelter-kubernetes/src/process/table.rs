//! Encode the process table as JSON in a read-only ELF section. Only
//! strings, unsigned integers and arrays can occur in a binding contract.
//! Count and emit with the same const function so the section has no padding.
use spelter::BindingContract;

struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Writer<'_> {
    const fn byte(&mut self, byte: u8) {
        if !self.out.is_empty() {
            self.out[self.len] = byte;
        }
        self.len += 1;
    }

    const fn number(&mut self, value: u64) {
        if value >= 10 {
            self.number(value / 10);
        }
        self.byte(b'0' + (value % 10) as u8);
    }

    const fn text(&mut self, value: &str) {
        let bytes = value.as_bytes();
        self.byte(b'"');
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match b {
                b'"' | b'\\' => {
                    self.byte(b'\\');
                    self.byte(b);
                }
                0..=31 => {
                    self.byte(b'\\');
                    self.byte(b'u');
                    self.byte(b'0');
                    self.byte(b'0');
                    self.byte(b'0' + b / 16);
                    self.byte(b"0123456789abcdef"[(b % 16) as usize]);
                }
                _ => self.byte(b),
            }
            i += 1;
        }
        self.byte(b'"');
    }

    const fn encode(&mut self, value: BindingContract) {
        match value {
            BindingContract::Fields(label, fields) => {
                self.byte(b'[');
                self.text(label);
                self.byte(b',');
                self.byte(b'[');
                let mut i = 0;
                while i < fields.len() {
                    if i != 0 {
                        self.byte(b',');
                    }
                    let (name, ty, nested) = fields[i];
                    self.byte(b'[');
                    self.text(name);
                    self.byte(b',');
                    self.text(ty);
                    self.byte(b',');
                    self.encode(nested);
                    self.byte(b']');
                    i += 1;
                }
                self.byte(b']');
                self.byte(b']');
            }
            BindingContract::Opaque => {
                self.byte(b'n');
                self.byte(b'u');
                self.byte(b'l');
                self.byte(b'l');
            }
            BindingContract::Label(s) => self.text(s),
            BindingContract::Number(n) => self.number(n),
            BindingContract::Group(group) => {
                self.byte(b'[');
                let mut i = 0;
                while i < group.len() {
                    if i != 0 {
                        self.byte(b',');
                    }
                    self.encode(group[i]);
                    i += 1;
                }
                self.byte(b']');
            }
        }
    }
}

pub const fn length(table: BindingContract) -> usize {
    let mut counter = Writer {
        out: &mut [],
        len: 0,
    };
    counter.encode(table);
    counter.len
}

pub const fn bytes<const N: usize>(table: BindingContract) -> [u8; N] {
    let mut out = [0; N];
    let mut writer = Writer {
        out: &mut out,
        len: 0,
    };
    writer.encode(table);
    assert!(writer.len == N);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use BindingContract::*;

    #[test]
    fn embedded_contract_matches_the_ordinary_serde_projection() {
        const TABLE: BindingContract = Group(&[
            Label("α\"\\\x00\t\r\n\x1f"),
            Group(&[Number(0), Number(u64::MAX), Group(&[])]),
            Fields(
                "Api",
                &[("left", "A", Opaque), ("right", "B", Fields("C", &[]))],
            ),
        ]);
        const ENCODED: [u8; length(TABLE)] = bytes(TABLE);
        let value: serde_json::Value = serde_json::from_slice(&ENCODED).unwrap();
        assert_eq!(value, serde_json::to_value(TABLE).unwrap());
    }
}
