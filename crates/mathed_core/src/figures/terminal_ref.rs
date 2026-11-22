//! Canonical terminal references carried by `\app` figures.

/// A canonical terminal figure reference.
///
/// The document carries only the public reference, never a socket, endpoint,
/// credential or host registry key. See H2/H7 in
/// `emthin/docs/HERDR_INTEGRATION_SPEC.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalRef {
    /// `hc://<32 lowercase hex>/t<N>`: a Core ID and its monotonic address.
    Core { core_id: String, terminal: u32 },
    /// `herdr-local://<32 lowercase hex>/<percent-encoded pane>`.
    HerdrLocal { profile: String, pane: String },
}

impl TerminalRef {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim().trim_matches(['"', '\'']);
        if let Some(rest) = text.strip_prefix("hc://") {
            let (core_id, address) = rest
                .split_once('/')
                .ok_or_else(|| "terminal: Core reference needs `hc://<id>/t<N>`".to_owned())?;
            if !is_lower_hex_32(core_id) {
                return Err("terminal: Core ID must be 32 lowercase hex digits".into());
            }
            let number = address
                .strip_prefix('t')
                .ok_or_else(|| "terminal: Core address must start with `t`".to_owned())?;
            if number.is_empty()
                || number.starts_with('0')
                || !number.bytes().all(|b| b.is_ascii_digit())
            {
                return Err("terminal: Core address must be a positive canonical decimal".into());
            }
            let terminal = number
                .parse::<u32>()
                .map_err(|_| "terminal: Core address is out of range".to_owned())?;
            if terminal == 0 {
                return Err("terminal: Core address must be positive".into());
            }
            return Ok(Self::Core {
                core_id: core_id.to_owned(),
                terminal,
            });
        }
        if let Some(rest) = text.strip_prefix("herdr-local://") {
            let (profile, pane) = rest.split_once('/').ok_or_else(|| {
                "terminal: legacy reference needs `herdr-local://<id>/<pane>`".to_owned()
            })?;
            if !is_lower_hex_32(profile) {
                return Err("terminal: legacy profile must be 32 lowercase hex digits".into());
            }
            validate_pane(pane)?;
            return Ok(Self::HerdrLocal {
                profile: profile.to_owned(),
                pane: pane.to_owned(),
            });
        }
        Err("terminal: only `hc://` or `herdr-local://` references are supported".into())
    }

    pub fn canonical(&self) -> String {
        match self {
            Self::Core { core_id, terminal } => format!("hc://{core_id}/t{terminal}"),
            Self::HerdrLocal { profile, pane } => format!("herdr-local://{profile}/{pane}"),
        }
    }

    pub fn is_core(&self) -> bool {
        matches!(self, Self::Core { .. })
    }
}

/// How a figure is bound, after parsing its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FigureBinding<'a> {
    Wayland {
        id: Option<&'a str>,
        launch: Option<&'a str>,
    },
    Terminal(&'a TerminalRef),
    Invalid(&'a str),
    Unbound,
}

fn is_lower_hex_32(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_pane(pane: &str) -> Result<(), String> {
    if pane.is_empty() {
        return Err("terminal: legacy pane is empty".into());
    }
    let bytes = pane.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let Some(hex) = bytes.get(index + 1..index + 3) else {
                return Err("terminal: truncated percent escape in pane".into());
            };
            if !hex
                .iter()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
            {
                return Err("terminal: pane percent escapes must be uppercase hex".into());
            }
            let decoded = u8::from_str_radix(std::str::from_utf8(hex).unwrap(), 16)
                .map_err(|_| "terminal: invalid pane escape".to_owned())?;
            if decoded.is_ascii_alphanumeric() || matches!(decoded, b'-' | b'.' | b'_' | b'~') {
                return Err("terminal: pane percent-encodes an unreserved byte".into());
            }
            index += 3;
        } else if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            index += 1;
        } else {
            return Err("terminal: pane contains a byte that must be percent-encoded".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_core_references_round_trip() {
        let text = "hc://6ab09a20fd1288983dfbbac2bb349231/t3";
        let parsed = TerminalRef::parse(text).expect("canonical core");
        assert_eq!(parsed.canonical(), text);
        assert!(parsed.is_core());
    }

    #[test]
    fn malformed_core_references_are_rejected() {
        for text in [
            "hc://6AB09A20FD1288983DFBBAC2BB349231/t3",
            "hc://6ab09a20fd1288983dfbbac2bb34923/t3",
            "hc://6ab09a20fd1288983dfbbac2bb349231/t0",
            "hc://6ab09a20fd1288983dfbbac2bb349231/t03",
            "hc://6ab09a20fd1288983dfbbac2bb349231/3",
            "https://example/t3",
        ] {
            assert!(TerminalRef::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn legacy_panes_use_canonical_percent_encoding() {
        let text = "herdr-local://0123456789abcdef0123456789abcdef/pane%20one";
        let parsed = TerminalRef::parse(text).expect("legacy pane");
        assert_eq!(parsed.canonical(), text);
        for bad in [
            "herdr-local://0123456789abcdef0123456789abcdef/pane one",
            "herdr-local://0123456789abcdef0123456789abcdef/pane%2",
            "herdr-local://0123456789abcdef0123456789abcdef/pane%41",
            "herdr-local://0123456789abcdef0123456789abcdef/",
        ] {
            assert!(TerminalRef::parse(bad).is_err(), "{bad}");
        }
    }
}
