//! Reads and writes script files. SSMS saves UTF-8 with BOM, UTF-16 or the ANSI code page.

use std::{fs, io, path::Path};

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

pub fn read_script(path: &Path) -> io::Result<String> {
    Ok(decode(&fs::read(path)?))
}

pub(crate) fn decode(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => match std::str::from_utf8(bytes) {
            Ok(text) => text.to_string(),
            Err(_) => ansi().decode_without_bom_handling(bytes).0.into_owned(),
        },
    }
}

/// Always writes UTF-8 with BOM: it holds every character and SSMS detects it reliably.
/// The file is replaced in one step so a failed write cannot destroy the old version.
pub fn write_script(path: &Path, text: &str) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".sqlnook-tmp");
    let temp = path.with_file_name(name);
    fs::write(&temp, [UTF8_BOM, text.as_bytes()].concat())?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn ansi() -> &'static encoding_rs::Encoding {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        safe fn GetACP() -> u32;
    }
    match GetACP() {
        1250 => encoding_rs::WINDOWS_1250,
        1251 => encoding_rs::WINDOWS_1251,
        1253 => encoding_rs::WINDOWS_1253,
        1254 => encoding_rs::WINDOWS_1254,
        _ => encoding_rs::WINDOWS_1252,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_what_ssms_writes() {
        assert_eq!(decode("select 'ğ'".as_bytes()), "select 'ğ'");
        assert_eq!(decode(b"\xEF\xBB\xBFselect 1"), "select 1");
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("ş1".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode(&utf16), "ş1");
        assert_eq!(decode(b"a\xE7b"), "açb");
    }

    #[test]
    fn write_replaces_the_file() {
        let path = std::env::temp_dir().join(format!("sqlnook-test-{}.sql", std::process::id()));
        write_script(&path, "one").unwrap();
        write_script(&path, "iki ş").unwrap();
        assert_eq!(read_script(&path).unwrap(), "iki ş");
        fs::remove_file(path).unwrap();
    }
}
