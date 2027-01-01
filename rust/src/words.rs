//! The words of a packet's name and of a search: those of Lucene's ClassicTokenizer, in lower case and
//! without accents. UTF-16 units count one at a time: nothing above U+FFFF is part of a word.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::names::lower;

/// Longer words are left out.
const MAX_WORD: usize = 255;

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Letter,
    Digit,
    /// a vowel mark of Thai: part of a word, but no letter
    Mark,
    /// a word of its own: Chinese and Japanese
    Alone,
    Other,
}

fn class(c: char) -> Class {
    if c.is_ascii() {
        return match c {
            'a'..='z' | 'A'..='Z' => Class::Letter,
            '0'..='9' => Class::Digit,
            _ => Class::Other,
        };
    }
    let Ok(c) = u16::try_from(u32::from(c)) else {
        return Class::Other;
    };
    let within = |ranges: &[(u16, u16)]| {
        let after = ranges.partition_point(|(start, _)| *start <= c);
        after > 0 && c <= ranges[after - 1].1
    };
    if within(ALONE) {
        Class::Alone
    } else if within(LETTERS) {
        Class::Letter
    } else if within(DIGITS) {
        Class::Digit
    } else if (0x0E00..=0x0E59).contains(&c) {
        Class::Mark
    } else {
        Class::Other
    }
}

/// Splits texts into words. It keeps its memory from one text to the next.
#[derive(Default)]
pub struct Splitter {
    text: Vec<(char, Class)>,
    word: String,
}

impl Splitter {
    pub fn split(&mut self, text: &str, mut each: impl FnMut(&str)) {
        self.text.clear();
        // Jerry's is one word
        let chars = text.chars().filter(|c| !matches!(c, '\'' | '’'));
        self.text.extend(chars.map(|c| (c, class(c))));
        let mut start = 0;
        while start < self.text.len() {
            let end = match self.text[start].1 {
                Class::Other => {
                    start += 1;
                    continue;
                }
                Class::Alone => start + 1,
                _ => self.end_of_word(start),
            };
            if end - start <= MAX_WORD {
                self.word.clear();
                for &(c, _) in &self.text[start..end] {
                    push_folded(&mut self.word, c);
                }
                each(&self.word);
            }
            start = end;
        }
    }

    pub fn words(&mut self, text: &str) -> Vec<String> {
        let mut words = Vec::new();
        self.split(text, |word| words.push(word.into()));
        words
    }

    fn end_of_run(&self, start: usize, of: &[Class]) -> usize {
        let run = self.text[start..].iter().take_while(|(_, class)| of.contains(class));
        start + run.count()
    }

    fn is_one_of(&self, at: usize, signs: [char; 2]) -> bool {
        self.text.get(at).is_some_and(|(c, _)| signs.contains(c))
    }

    /// Letters and digits; also AT&T and a@b, and with digits 05/12 and 1,5.
    fn end_of_word(&self, start: usize) -> usize {
        use Class::*;
        let mut longest = self.end_of_run(start, &[Letter, Digit, Mark]);
        if self.is_one_of(longest, ['&', '@']) && self.end_of_run(start, &[Letter]) == longest {
            let end = self.end_of_run(longest + 1, &[Letter]);
            return if end > longest + 1 { end } else { longest };
        }
        if !self.is_one_of(longest, ['/', ',']) {
            return longest;
        }
        // every other part has a digit, from the first or from the second on
        for mut with_digit in [true, false] {
            let mut part = start;
            loop {
                let end = match with_digit {
                    true => self.end_of_run(part, &[Letter, Digit]),
                    false => self.end_of_run(part, &[Letter, Digit, Mark]),
                };
                let has_digit = self.text[part..end].iter().any(|(_, class)| *class == Digit);
                if end == part || (with_digit && !has_digit) {
                    break;
                }
                longest = longest.max(end);
                if !self.is_one_of(end, ['/', ',']) {
                    break;
                }
                part = end + 1;
                with_digit = !with_digit;
            }
        }
        longest
    }
}

fn push_folded(word: &mut String, c: char) {
    static LETTERS: LazyLock<HashMap<char, &str>> = LazyLock::new(|| {
        let rows = FOLDED.iter();
        rows.flat_map(|(to, from)| from.chars().map(|c| (c, *to))).collect()
    });
    let c = lower(c);
    let folded = if c.is_ascii() { None } else { LETTERS.get(&c) };
    match folded {
        Some(folded) => word.push_str(folded),
        None => word.push(c),
    }
}

/// Two bits of 64 for a word: a name can only have it when it has both.
pub fn bits(word: &str) -> u64 {
    // FNV-1a, then its best bits
    let hash = word.bytes().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    1 << (hash >> 58) | 1 << (hash >> 52 & 63)
}

/// Chinese and Japanese, but not Korean
const ALONE: &[(u16, u16)] = &[
    (0x3040, 0x312F),
    (0x31F0, 0x31FF),
    (0x3300, 0x337F),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xF900, 0xFAFF),
    (0xFF65, 0xFF9F),
];
/// letters of Unicode 3 outside ASCII, without those of Chinese and Japanese
#[rustfmt::skip]
const LETTERS: &[(u16, u16)] = &[
    (0x00AA, 0x00AA), (0x00B5, 0x00B5), (0x00BA, 0x00BA), (0x00C0, 0x00D6), (0x00D8, 0x00F6), (0x00F8, 0x021F),
    (0x0222, 0x0233), (0x0250, 0x02AD), (0x02B0, 0x02B8), (0x02BB, 0x02C1), (0x02D0, 0x02D1), (0x02E0, 0x02E4),
    (0x02EE, 0x02EE), (0x037A, 0x037A), (0x0386, 0x0386), (0x0388, 0x038A), (0x038C, 0x038C), (0x038E, 0x03A1),
    (0x03A3, 0x03CE), (0x03D0, 0x03D7), (0x03DA, 0x03F3), (0x0400, 0x0481), (0x048C, 0x04C4), (0x04C7, 0x04C8),
    (0x04CB, 0x04CC), (0x04D0, 0x04F5), (0x04F8, 0x04F9), (0x0531, 0x0556), (0x0559, 0x0559), (0x0561, 0x0587),
    (0x05D0, 0x05EA), (0x05F0, 0x05F2), (0x0621, 0x063A), (0x0640, 0x064A), (0x0671, 0x06D3), (0x06D5, 0x06D5),
    (0x06E5, 0x06E6), (0x06FA, 0x06FC), (0x0710, 0x0710), (0x0712, 0x072C), (0x0780, 0x07A5), (0x0905, 0x0939),
    (0x093D, 0x093D), (0x0950, 0x0950), (0x0958, 0x0961), (0x0985, 0x098C), (0x098F, 0x0990), (0x0993, 0x09A8),
    (0x09AA, 0x09B0), (0x09B2, 0x09B2), (0x09B6, 0x09B9), (0x09DC, 0x09DD), (0x09DF, 0x09E1), (0x09F0, 0x09F1),
    (0x0A05, 0x0A0A), (0x0A0F, 0x0A10), (0x0A13, 0x0A28), (0x0A2A, 0x0A30), (0x0A32, 0x0A33), (0x0A35, 0x0A36),
    (0x0A38, 0x0A39), (0x0A59, 0x0A5C), (0x0A5E, 0x0A5E), (0x0A72, 0x0A74), (0x0A85, 0x0A8B), (0x0A8D, 0x0A8D),
    (0x0A8F, 0x0A91), (0x0A93, 0x0AA8), (0x0AAA, 0x0AB0), (0x0AB2, 0x0AB3), (0x0AB5, 0x0AB9), (0x0ABD, 0x0ABD),
    (0x0AD0, 0x0AD0), (0x0AE0, 0x0AE0), (0x0B05, 0x0B0C), (0x0B0F, 0x0B10), (0x0B13, 0x0B28), (0x0B2A, 0x0B30),
    (0x0B32, 0x0B33), (0x0B36, 0x0B39), (0x0B3D, 0x0B3D), (0x0B5C, 0x0B5D), (0x0B5F, 0x0B61), (0x0B85, 0x0B8A),
    (0x0B8E, 0x0B90), (0x0B92, 0x0B95), (0x0B99, 0x0B9A), (0x0B9C, 0x0B9C), (0x0B9E, 0x0B9F), (0x0BA3, 0x0BA4),
    (0x0BA8, 0x0BAA), (0x0BAE, 0x0BB5), (0x0BB7, 0x0BB9), (0x0C05, 0x0C0C), (0x0C0E, 0x0C10), (0x0C12, 0x0C28),
    (0x0C2A, 0x0C33), (0x0C35, 0x0C39), (0x0C60, 0x0C61), (0x0C85, 0x0C8C), (0x0C8E, 0x0C90), (0x0C92, 0x0CA8),
    (0x0CAA, 0x0CB3), (0x0CB5, 0x0CB9), (0x0CDE, 0x0CDE), (0x0CE0, 0x0CE1), (0x0D05, 0x0D0C), (0x0D0E, 0x0D10),
    (0x0D12, 0x0D28), (0x0D2A, 0x0D39), (0x0D60, 0x0D61), (0x0D85, 0x0D96), (0x0D9A, 0x0DB1), (0x0DB3, 0x0DBB),
    (0x0DBD, 0x0DBD), (0x0DC0, 0x0DC6), (0x0E01, 0x0E30), (0x0E32, 0x0E33), (0x0E40, 0x0E46), (0x0E81, 0x0E82),
    (0x0E84, 0x0E84), (0x0E87, 0x0E88), (0x0E8A, 0x0E8A), (0x0E8D, 0x0E8D), (0x0E94, 0x0E97), (0x0E99, 0x0E9F),
    (0x0EA1, 0x0EA3), (0x0EA5, 0x0EA5), (0x0EA7, 0x0EA7), (0x0EAA, 0x0EAB), (0x0EAD, 0x0EB0), (0x0EB2, 0x0EB3),
    (0x0EBD, 0x0EBD), (0x0EC0, 0x0EC4), (0x0EC6, 0x0EC6), (0x0EDC, 0x0EDD), (0x0F00, 0x0F00), (0x0F40, 0x0F47),
    (0x0F49, 0x0F6A), (0x0F88, 0x0F8B), (0x1000, 0x1021), (0x1023, 0x1027), (0x1029, 0x102A), (0x1050, 0x1055),
    (0x10A0, 0x10C5), (0x10D0, 0x10F6), (0x1100, 0x1159), (0x115F, 0x11A2), (0x11A8, 0x11F9), (0x1200, 0x1206),
    (0x1208, 0x1246), (0x1248, 0x1248), (0x124A, 0x124D), (0x1250, 0x1256), (0x1258, 0x1258), (0x125A, 0x125D),
    (0x1260, 0x1286), (0x1288, 0x1288), (0x128A, 0x128D), (0x1290, 0x12AE), (0x12B0, 0x12B0), (0x12B2, 0x12B5),
    (0x12B8, 0x12BE), (0x12C0, 0x12C0), (0x12C2, 0x12C5), (0x12C8, 0x12CE), (0x12D0, 0x12D6), (0x12D8, 0x12EE),
    (0x12F0, 0x130E), (0x1310, 0x1310), (0x1312, 0x1315), (0x1318, 0x131E), (0x1320, 0x1346), (0x1348, 0x135A),
    (0x13A0, 0x13F4), (0x1401, 0x166C), (0x166F, 0x1676), (0x1681, 0x169A), (0x16A0, 0x16EA), (0x1780, 0x17B3),
    (0x1820, 0x1877), (0x1880, 0x18A8), (0x1E00, 0x1E9B), (0x1EA0, 0x1EF9), (0x1F00, 0x1F15), (0x1F18, 0x1F1D),
    (0x1F20, 0x1F45), (0x1F48, 0x1F4D), (0x1F50, 0x1F57), (0x1F59, 0x1F59), (0x1F5B, 0x1F5B), (0x1F5D, 0x1F5D),
    (0x1F5F, 0x1F7D), (0x1F80, 0x1FB4), (0x1FB6, 0x1FBC), (0x1FBE, 0x1FBE), (0x1FC2, 0x1FC4), (0x1FC6, 0x1FCC),
    (0x1FD0, 0x1FD3), (0x1FD6, 0x1FDB), (0x1FE0, 0x1FEC), (0x1FF2, 0x1FF4), (0x1FF6, 0x1FFC), (0x207F, 0x207F),
    (0x2102, 0x2102), (0x2107, 0x2107), (0x210A, 0x2113), (0x2115, 0x2115), (0x2119, 0x211D), (0x2124, 0x2124),
    (0x2126, 0x2126), (0x2128, 0x2128), (0x212A, 0x212D), (0x212F, 0x2131), (0x2133, 0x2139), (0x3005, 0x3006),
    (0x3031, 0x3035), (0x3131, 0x318E), (0x31A0, 0x31B7), (0xA000, 0xA48C), (0xAC00, 0xD7A3), (0xFB00, 0xFB06),
    (0xFB13, 0xFB17), (0xFB1D, 0xFB1D), (0xFB1F, 0xFB28), (0xFB2A, 0xFB36), (0xFB38, 0xFB3C), (0xFB3E, 0xFB3E),
    (0xFB40, 0xFB41), (0xFB43, 0xFB44), (0xFB46, 0xFBB1), (0xFBD3, 0xFD3D), (0xFD50, 0xFD8F), (0xFD92, 0xFDC7),
    (0xFDF0, 0xFDFB), (0xFE70, 0xFE72), (0xFE74, 0xFE74), (0xFE76, 0xFEFC), (0xFF21, 0xFF3A), (0xFF41, 0xFF5A),
    (0xFFA0, 0xFFBE), (0xFFC2, 0xFFC7), (0xFFCA, 0xFFCF), (0xFFD2, 0xFFD7), (0xFFDA, 0xFFDC),
];
#[rustfmt::skip]
const DIGITS: &[(u16, u16)] = &[
    (0x0660, 0x0669), (0x06F0, 0x06F9), (0x0966, 0x096F), (0x09E6, 0x09EF), (0x0A66, 0x0A6F), (0x0AE6, 0x0AEF),
    (0x0B66, 0x0B6F), (0x0BE7, 0x0BEF), (0x0C66, 0x0C6F), (0x0CE6, 0x0CEF), (0x0D66, 0x0D6F), (0x0E50, 0x0E59),
    (0x0ED0, 0x0ED9), (0x0F20, 0x0F29), (0x1040, 0x1049), (0x1369, 0x1371), (0x17E0, 0x17E9), (0x1810, 0x1819),
    (0xFF10, 0xFF19),
];
/// what is written instead of other letters, by letter in lower case
const FOLDED: &[(&str, &str)] = &[
    ("0", "０"),
    ("1", "１"),
    ("2", "２"),
    ("3", "３"),
    ("4", "４"),
    ("5", "５"),
    ("6", "６"),
    ("7", "７"),
    ("8", "８"),
    ("9", "９"),
    ("B", "ʙ"),
    ("C", "ʗ"),
    ("G", "ǥǧɢʛ"),
    ("H", "ʜ"),
    ("I", "İɪ"),
    ("L", "ʟ"),
    ("N", "ɴ"),
    ("OE", "ɶ"),
    ("R", "ʀʁ"),
    ("Y", "ʏ"),
    ("a", "àáâãäåāăąǎǟǡǻȁȃȧɐəɚḁẚạảấầẩẫậắằẳẵặａ"),
    ("ae", "æǣǽ"),
    ("b", "ƀƃɓḃḅḇｂ"),
    ("c", "çćĉċčƈɕḉｃ"),
    ("d", "ðďđƌɖɗḋḍḏḑḓｄ"),
    ("dz", "ǆǳʣʥ"),
    ("e", "èéêëēĕėęěǝȅȇȩɘɛɜɝɞʚḕḗḙḛḝẹẻẽếềểễệｅ"),
    ("f", "ƒḟẛｆ"),
    ("ff", "ﬀ"),
    ("ffi", "ﬃ"),
    ("ffl", "ﬄ"),
    ("fi", "ﬁ"),
    ("fl", "ﬂ"),
    ("g", "ĝğġģǵɠɡḡｇ"),
    ("h", "ĥħȟɥɦḣḥḧḩḫẖｈ"),
    ("hv", "ƕ"),
    ("i", "ìíîïĩīĭįıǐȉȋɨḭḯỉịｉ"),
    ("ij", "ĳ"),
    ("j", "ĵǰɟʄʝｊ"),
    ("k", "ķƙǩʞḱḳḵｋ"),
    ("l", "ĺļľŀłƚɫɬɭḷḹḻḽｌ"),
    ("lj", "ǉ"),
    ("ls", "ʪ"),
    ("lz", "ʫ"),
    ("m", "ɯɰɱḿṁṃｍ"),
    ("n", "ñńņňŉŋƞǹɲɳṅṇṉṋⁿｎ"),
    ("nj", "ǌ"),
    ("o", "òóôõöøōŏőơǒǫǭǿȍȏȫȭȯȱɔɵṍṏṑṓọỏốồổỗộớờởỡợｏ"),
    ("oe", "œ"),
    ("ou", "ȣ"),
    ("p", "ƥṕṗｐ"),
    ("q", "ĸʠｑ"),
    ("r", "ŕŗřȑȓɼɽɾɿṙṛṝṟｒ"),
    ("s", "śŝşšſșʂṡṣṥṧṩｓ"),
    ("ss", "ß"),
    ("st", "ﬆ"),
    ("t", "ţťŧƫƭțʇʈṫṭṯṱẗｔ"),
    ("tc", "ʨ"),
    ("th", "þ"),
    ("ts", "ʦ"),
    ("u", "ùúûüũūŭůűųưǔǖǘǚǜȕȗʉṳṵṷṹṻụủứừửữựｕ"),
    ("v", "ʋʌṽṿｖ"),
    ("w", "ŵƿʍẁẃẅẇẉẘｗ"),
    ("x", "ẋẍｘ"),
    ("y", "ýÿŷƴȳʎẏẙỳỵỷỹｙ"),
    ("z", "źżžƶȝȥʐʑẑẓẕｚ"),
];
