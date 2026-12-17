use anyhow::{Context, Result, ensure};
use serde_json::Value;

// Blank comments in place so serde's line and column diagnostics still apply.
pub(super) fn parse(bytes: &mut [u8]) -> Result<Value> {
    let mut i = 0;
    let mut comma = None;
    let mut quoted = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if quoted {
            match byte {
                b'\\' => i += 1,
                b'"' => quoted = false,
                _ => {}
            }
        } else if byte == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                bytes[i] = b' ';
                i += 1;
            }
            continue;
        } else if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            bytes[i..i + 2].fill(b' ');
            i += 2;
            while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                if bytes[i] != b'\n' {
                    bytes[i] = b' ';
                }
                i += 1;
            }
            ensure!(i + 1 < bytes.len(), "unterminated comment");
            bytes[i..i + 2].fill(b' ');
            i += 2;
            continue;
        } else if !byte.is_ascii_whitespace() {
            if matches!(byte, b']' | b'}')
                && let Some(at) = comma
            {
                bytes[at] = b' ';
            }
            quoted = byte == b'"';
            comma = (byte == b',').then_some(i);
        }
        i += 1;
    }
    serde_json::from_slice(bytes).context("invalid configuration")
}

#[cfg(test)]
mod tests {
    fn parse(bytes: &[u8]) -> anyhow::Result<serde_json::Value> {
        super::parse(&mut bytes.to_vec())
    }

    #[test]
    fn accepts_comments_and_trailing_commas() -> anyhow::Result<()> {
        let value = parse(
            br#"{
                // a line comment
                "tasks": {"build": "deno run main.ts",},
                /* block */ "imports": {"a": "https://example.com/a.ts"},
            }"#,
        )?;
        assert_eq!(value["tasks"]["build"], "deno run main.ts");
        assert_eq!(value["imports"]["a"], "https://example.com/a.ts");
        Ok(())
    }

    #[test]
    fn keeps_comment_markers_inside_strings() -> anyhow::Result<()> {
        let value = parse(br#"{"url": "https://example.com/*x*/\"//\""}"#)?;
        assert_eq!(value["url"], "https://example.com/*x*/\"//\"");
        Ok(())
    }

    #[test]
    fn rejects_malformed_documents() {
        assert!(parse(b"{/* open").is_err());
        assert!(parse(b"{\"a\": 1 // end").is_err());
        assert!(parse(b"{\"a\": }").is_err());
    }
}
