//! Text encodings of the user's data files. Turkish Excel saves "CSV (virgülle ayrılmış)" in Windows-1254, where
//! ş, ğ, ı and İ are single bytes; Muhatap reads such a file and writes it back in the same encoding, so the user's
//! Excel keeps opening it as before. Only UTF-8 and Windows-1254 exist here (no external crate needed).

use anyhow::{Result, bail};

/// How a data file's bytes are to be read and written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextEncoding {
    /// UTF-8, with or without a byte-order mark (the mark stays where it was).
    #[default]
    Utf8,
    /// Windows-1254 (Turkish ANSI), what Excel writes for a plain CSV on a Turkish system.
    Windows1254,
}

/// Windows-1254 bytes 0x80..=0xFF. Bytes the code page leaves undefined map to the C1 control with the same value,
/// so every byte decodes and encodes back unchanged.
const CP1254_HIGH: [u16; 128] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D,
    0x008E, 0x008F, // 0x80
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D,
    0x009E, 0x0178, // 0x90
    0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD,
    0x00AE, 0x00AF, // 0xA0
    0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC, 0x00BD,
    0x00BE, 0x00BF, // 0xB0
    0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7, 0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD,
    0x00CE, 0x00CF, // 0xC0
    0x011E, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x0130,
    0x015E, 0x00DF, // 0xD0
    0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED,
    0x00EE, 0x00EF, // 0xE0
    0x011F, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7, 0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x0131,
    0x015F, 0x00FF, // 0xF0
];

/// A file in UTF-16 ("Unicode Metin" from Excel): it is neither encoding here, so it is refused instead of being read
/// as Windows-1254 junk (and broken by the first write).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utf16Text;

impl std::fmt::Display for Utf16Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file is UTF-16 text (Excel \"Unicode Text\"); save it from Excel as \"CSV UTF-8\"")
    }
}

impl std::error::Error for Utf16Text {}

/// Whether `bytes` are UTF-16 text: a UTF-16 byte-order mark, or (without one) NUL bytes in a quarter or more of the
/// even or odd places of the start and far fewer in the other ones, which ASCII letters in UTF-16 give and no UTF-8 or
/// Windows-1254 text has.
///
/// A run of NULs is not UTF-16: a file cut short by a crash or a power cut can end in one (NTFS fills the lost tail
/// with zeros), and it puts as many NULs in the even places as in the odd ones. Such a file is still read as text, so
/// the list keeps its contacts instead of being refused as "Unicode text". A NUL run at the end is left out first, so
/// a UTF-16 file with such a tail is still recognised.
pub fn is_utf16(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
        return true;
    }
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let sample = &bytes[..end.min(1024)];
    let pairs = sample.len() / 2;
    let nuls = |parity: usize| sample.iter().skip(parity).step_by(2).filter(|&&b| b == 0).count();
    let (even, odd) = (nuls(0), nuls(1));
    let one_parity = |here: usize, there: usize| here * 4 >= pairs && there * 4 < here;
    pairs > 0 && (one_parity(even, odd) || one_parity(odd, even))
}

/// The file's text as UTF-8 bytes and the encoding it was in: valid UTF-8 is taken as it is (BOM included),
/// anything else is read as Windows-1254. UTF-16 text is caught first with [`is_utf16`].
pub fn to_utf8(bytes: Vec<u8>) -> (Vec<u8>, TextEncoding) {
    if std::str::from_utf8(&bytes).is_ok() {
        return (bytes, TextEncoding::Utf8);
    }
    (decode_1254(&bytes).into_bytes(), TextEncoding::Windows1254)
}

pub fn decode_1254(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b.checked_sub(0x80) {
            None => char::from(b),
            Some(i) => char::from_u32(u32::from(CP1254_HIGH[usize::from(i)])).unwrap_or('?'),
        })
        .collect()
}

/// `text` in `encoding`. A character Windows-1254 cannot hold (an emoji, Arabic letters) is an error rather than a
/// silent `?`, so nothing the user typed is lost.
pub fn encode(text: &str, encoding: TextEncoding) -> Result<Vec<u8>> {
    match encoding {
        TextEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        TextEncoding::Windows1254 => {
            let mut out = Vec::with_capacity(text.len());
            for ch in text.chars() {
                let code = u32::from(ch);
                if code < 0x80 {
                    out.push(code as u8);
                    continue;
                }
                match CP1254_HIGH.iter().position(|&u| u32::from(u) == code) {
                    Some(i) => out.push(0x80 + i as u8),
                    None => bail!(
                        "\"{ch}\" cannot be stored in this file, which is saved as Turkish ANSI (Windows-1254); \
                         save it from Excel as \"CSV UTF-8\" to allow any character"
                    ),
                }
            }
            Ok(out)
        }
    }
}

/// [`encode`] for text that was produced from UTF-8 bytes (a record built by the csv writer).
pub fn encode_bytes(utf8: &[u8], encoding: TextEncoding) -> Result<Vec<u8>> {
    match encoding {
        TextEncoding::Utf8 => Ok(utf8.to_vec()),
        TextEncoding::Windows1254 => encode(&String::from_utf8_lossy(utf8), encoding),
    }
}

/// `text` with every character `encoding` cannot hold replaced by `?`; `None` when it fits as it is.
///
/// For the fields of Muhatap's own files that Muhatap fills itself (a phone-book name with an emoji, an archive
/// path): the user cannot change them on the card, so a strict [`encode`] would refuse the row on every try. What the
/// user typed stays strict, so nothing they wrote is lost without them knowing.
pub fn fit(text: &str, encoding: TextEncoding) -> Option<String> {
    let holds = |ch: char| u32::from(ch) < 0x80 || CP1254_HIGH.iter().any(|&u| u32::from(u) == u32::from(ch));
    match encoding {
        TextEncoding::Utf8 => None,
        TextEncoding::Windows1254 if text.chars().all(holds) => None,
        TextEncoding::Windows1254 => Some(text.chars().map(|ch| if holds(ch) { ch } else { '?' }).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turkish_ansi_round_trips_and_utf8_is_left_alone() {
        // "Ayşe Örnek;İzmir;ığü" as Turkish Excel saves it.
        let ansi = b"Ay\xFEe \xD6rnek;\xDDzmir;\xFD\xF0\xFC".to_vec();
        let (utf8, enc) = to_utf8(ansi.clone());
        assert_eq!(enc, TextEncoding::Windows1254);
        assert_eq!(String::from_utf8(utf8.clone()).unwrap(), "Ayşe Örnek;İzmir;ığü");
        assert_eq!(encode_bytes(&utf8, enc).unwrap(), ansi);
        // Every byte survives, the undefined ones included.
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(encode(&decode_1254(&all), TextEncoding::Windows1254).unwrap(), all);
        let text = "Ayşe".as_bytes().to_vec();
        assert_eq!(to_utf8(text.clone()), (text, TextEncoding::Utf8));
        assert!(encode("☎", TextEncoding::Windows1254).is_err());
    }

    /// import note 6: Excel's "Unicode Metin" (UTF-16 with or without its mark) is recognised; Turkish ANSI and UTF-8
    /// are not taken for it.
    #[test]
    fn utf16_text_is_recognised() {
        let utf16le = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let mut marked = b"\xFF\xFE".to_vec();
        marked.extend(utf16le("Ad Soyad\tTelefon\r\nAyşe Örnek\t0555 000 00 01\r\n"));
        assert!(is_utf16(&marked));
        assert!(is_utf16(&utf16le("Ad Soyad;Telefon\r\n")), "without a byte-order mark");
        let big_endian: Vec<u8> = "Ad".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert!(is_utf16(&[b"\xFE\xFF".as_slice(), &big_endian].concat()));
        assert!(!is_utf16(b"Ay\xFEe \xD6rnek;0555 000 00 01\r\n"));
        assert!(!is_utf16("\u{feff}Ayşe;İzmir\n".as_bytes()));
        assert!(!is_utf16(b"") && !is_utf16(b"a"));
    }

    /// import check 5: a small list whose tail a crash or a power cut filled with NULs (300 bytes of text, then 700
    /// NULs) is still text, and so is one with such a run inside; UTF-16 keeps being recognised, with a NUL tail too.
    #[test]
    fn a_run_of_nuls_is_not_utf16() {
        let text = "Ad Soyad;Telefon\r\nAyşe Örnek;0555 000 00 01\r\n".repeat(7);
        let mut cut = text.as_bytes()[..300].to_vec();
        cut.extend([0; 700]);
        assert!(!is_utf16(&cut), "a NUL-filled tail");
        let inside = [&text.as_bytes()[..100], &[0; 400], &text.as_bytes()[..300]].concat();
        assert!(!is_utf16(&inside), "a NUL run inside");
        assert!(!is_utf16(&[0; 1000]), "nothing but NULs");
        let utf16le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(is_utf16(&[utf16le.as_slice(), &[0; 700]].concat()), "UTF-16 with a NUL tail");
        let big_endian: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert!(is_utf16(&big_endian), "big-endian without a byte-order mark");
    }
}
