//! Repairing the quote syntax of a CSV / TSV file in one streaming pass: a quote inside an
//! unquoted field, text after a field's closing quote, and a quoted field left open at the end of
//! the file are rewritten so the same value is written the way the format reads it. Records that
//! differ in field count are counted and listed, not rewritten.

use crate::csv::{self, Dialect, ScanEnd};
use crate::encoding::Codec;
use crate::jobs::{CancelToken, Progress};
use crate::text::TextBuf;
use std::io::{self, Write};

/// Most wrong-field-count records listed.
pub const PROBLEMS_MAX: usize = 10_000;

/// A record whose field count differs from the table's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// 1-based physical line where the record starts.
    pub line: u64,
    /// Byte offset where the record starts.
    pub at: u64,
    pub got: usize,
    pub want: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FixReport {
    pub records: u64,
    /// Fields written again so their quotes read back cleanly.
    pub repaired: u64,
    pub stray: u64,
    pub unclosed: u64,
    /// Records whose field count still differs from the table's.
    pub unrepaired: u64,
    pub problems: Vec<Problem>,
    pub capped: bool,
}

impl FixReport {
    pub fn add(&mut self, other: &FixReport) {
        self.records += other.records;
        self.repaired += other.repaired;
        self.stray += other.stray;
        self.unclosed += other.unclosed;
        self.unrepaired += other.unrepaired;
        if self.problems.len() < PROBLEMS_MAX {
            let room = PROBLEMS_MAX - self.problems.len();
            self.problems
                .extend(other.problems.iter().take(room).cloned());
        }
        self.capped |= other.capped;
    }

    pub fn summary(&self) -> String {
        format!(
            "records: {} (repaired {}, unrepaired {})",
            self.records, self.repaired, self.unrepaired
        )
    }
}

fn wrong_quotes(codec: &Codec, d: Dialect, raw: &[u8], unclosed: bool) -> Option<bool> {
    let text = codec.decode_lossy(raw);
    let t = text.as_bytes();
    let q = d.quote;
    if t.first() == Some(&q) {
        let inner = &t[1..];
        let closes = !inner.is_empty()
            && inner.last() == Some(&q)
            && inner[..inner.len() - 1].split(|&c| c == q).count() % 2 == 1;
        if !closes {
            return Some(unclosed);
        }
    } else if t.contains(&q) {
        return Some(false);
    }
    None
}

/// Streams `buf` to `out` with stray and unclosed quotes rewritten. `header` says the first record
/// names the columns, so the expected field count is its count; otherwise the most common count of
/// the first records is the table's. Returns `None` when cancelled.
pub fn fix_to<W: Write>(
    buf: &TextBuf,
    d: Dialect,
    header: bool,
    out: &mut W,
    cancel: &CancelToken,
    progress: Option<&Progress>,
) -> io::Result<Option<FixReport>> {
    let codec = buf.codec;
    let want = crate::csv_check::expected_fields(buf, d, header, cancel).unwrap_or(0);
    let read_err = || io::Error::other("could not read the document");
    let mut report = FixReport::default();
    let pre = d.first(buf).max((codec.bom_len as u64).min(buf.len()));
    out.write_all(&buf.read(0..pre).ok_or_else(read_err)?)?;
    let mut err: Option<io::Error> = None;
    let end = csv::for_each_record(buf, d, cancel, progress, |r| {
        let res = (|| -> io::Result<()> {
            report.records += 1;
            if want > 0 && r.fields.len() != want {
                report.unrepaired += 1;
                if report.problems.len() < PROBLEMS_MAX {
                    let (line, _) = buf.line_of(r.content.start);
                    report.problems.push(Problem {
                        line: line + 1,
                        at: r.content.start,
                        got: r.fields.len(),
                        want,
                    });
                } else {
                    report.capped = true;
                }
            }
            let mut pos = r.content.start;
            for (i, f) in r.fields.iter().enumerate() {
                let last = i + 1 == r.fields.len();
                let raw = buf.read(f.clone()).ok_or_else(read_err)?;
                if let Some(closed) =
                    wrong_quotes(&codec, d, &raw, r.unclosed && last && f.end >= buf.len())
                {
                    out.write_all(&buf.read(pos..f.start).ok_or_else(read_err)?)?;
                    let value = csv::field_value(&codec, d, &raw);
                    let fixed = codec.encode(&csv::quote_field(&value, d));
                    out.write_all(&fixed)?;
                    report.repaired += 1;
                    if closed {
                        report.unclosed += 1;
                    } else {
                        report.stray += 1;
                    }
                    pos = f.end;
                }
            }
            out.write_all(&buf.read(pos..r.next).ok_or_else(read_err)?)?;
            Ok(())
        })();
        match res {
            Ok(()) => true,
            Err(e) => {
                err = Some(e);
                false
            }
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    match end {
        ScanEnd::Cancelled => Ok(None),
        ScanEnd::Done => Ok(Some(report)),
        _ => Err(read_err()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{Codec, Encoding, NlByte};
    use crate::file::{OpenMode, Source};
    use crate::index::LineIndex;
    use std::io::Write;
    use std::sync::Arc;

    fn buf_with(data: &[u8], codec: Codec) -> TextBuf {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(data).unwrap();
        f.flush().unwrap();
        let src = Arc::new(Source::open(f.path(), OpenMode::Auto).unwrap());
        let idx = LineIndex::new(data.len() as u64);
        let mut t = TextBuf::new(src, idx, codec);
        t.blocking = true;
        t
    }

    fn fixed(data: &[u8], codec: Codec, d: Dialect, header: bool) -> (Vec<u8>, FixReport) {
        let t = buf_with(data, codec);
        let mut out = Vec::new();
        let r = fix_to(&t, d, header, &mut out, &CancelToken::new(), None)
            .unwrap()
            .unwrap();
        (out, r)
    }

    #[test]
    fn repairs_stray_and_unclosed_quotes() {
        let data = b"id,name,note\n1,ann,ok\n2,b\"ob,hi\n3,\"cy\"x,yo\n4,dan,\"open\n";
        let (out, r) = fixed(data, Codec::utf8(), Dialect::new(b','), true);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "id,name,note\n1,ann,ok\n2,\"b\"\"ob\",hi\n3,cyx,yo\n4,dan,\"open\n\""
        );
        assert_eq!(
            r,
            FixReport {
                records: 5,
                repaired: 3,
                stray: 2,
                unclosed: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn clean_records_are_copied_byte_for_byte() {
        let data = b"a,b\r\n1,\"x\r\n\"\"y\"\"\"\r\n2,z\r\n";
        let (out, r) = fixed(data, Codec::utf8(), Dialect::new(b','), true);
        assert_eq!(out, data);
        assert_eq!(r.records, 3);
        assert_eq!(r.repaired, 0);
        let preamble: &[u8] = b"sep=,\nk,v\n1,d\"x\n";
        let d = Dialect {
            start: 6,
            ..Dialect::new(b',')
        };
        let (out, r) = fixed(preamble, Codec::utf8(), d, true);
        assert_eq!(out, b"sep=,\nk,v\n1,\"d\"\"x\"\n");
        assert_eq!((r.records, r.repaired, r.stray), (2, 1, 1));
    }

    #[test]
    fn wrong_field_count_is_listed_and_not_rewritten() {
        let data = b"a,b\n1\n2,c\"d\n3,e\n";
        let (out, r) = fixed(data, Codec::utf8(), Dialect::new(b','), true);
        assert_eq!(out, b"a,b\n1\n2,\"c\"\"d\"\n3,e\n");
        assert_eq!((r.records, r.repaired, r.unrepaired), (4, 1, 1));
        assert_eq!(
            r.problems,
            [Problem {
                line: 2,
                at: 4,
                got: 1,
                want: 2
            }]
        );
    }

    #[test]
    fn repairs_utf16_quotes_in_the_files_encoding() {
        let codec = Codec::new(Encoding::Utf16Le, NlByte::Lf, 0);
        let data = codec.encode("id,name\n1,b\"ob\n");
        let (out, r) = fixed(&data, codec, Dialect::new(b','), true);
        assert_eq!(out, codec.encode("id,name\n1,\"b\"\"ob\"\n"));
        assert_eq!((r.records, r.repaired, r.stray), (2, 1, 1));
    }
}
