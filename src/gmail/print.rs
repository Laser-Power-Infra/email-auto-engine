//! The mail as a PDF, laid out like Gmail's "Print": the entry form carries this print with every register row
//! ("Gmail - <subject>.pdf"). Text only, in the PDF reader's own Helvetica, so no font file and no library is needed.

use crate::fetch::Parsed;

const PAGE_W: f32 = 595.0; // A4, in points
const PAGE_H: f32 = 842.0;
const MARGIN: f32 = 40.0;

/// Width of the characters 32..=126 in Helvetica, in thousandths of the font size (the font's own metrics).
const WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, // space to /
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, // 0 to ?
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, // @ to O
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556, // P to _
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556, // ` to o
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584, // p to ~
];

/// The byte of a character in the PDF's WinAnsi encoding.
fn win_ansi(c: char) -> Option<u8> {
    // 0x80..=0x9F; the C1 control characters stand in for the five unused places.
    const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    match c as u32 {
        0x20..=0x7E | 0xA0..=0xFF => Some(c as u8),
        _ => HIGH.chars().position(|high| high == c).map(|at| 0x80 + at as u8),
    }
}

/// One line of text as WinAnsi bytes.
// shortcut: a character outside WinAnsi (Hindi, Chinese, emoji) prints as "?"; embed a Unicode font if such mails become common
fn encode(text: &str) -> Vec<u8> {
    let invisible = |c: &char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{feff}' | '\u{ad}');
    text.replace('₹', "Rs.").replace('\t', "    ").chars().filter(|c| !invisible(c)).map(|c| win_ansi(c).unwrap_or(b'?')).collect()
}

/// Width of the text in points.
// shortcut: bold is measured as regular plus 8 %, close enough for where a line breaks
fn width(text: &[u8], size: f32, bold: bool) -> f32 {
    let units: u32 = text.iter().map(|b| WIDTHS.get(b.wrapping_sub(32) as usize).map_or(556, |w| *w as u32)).sum();
    units as f32 * size / 1000.0 * if bold { 1.08 } else { 1.0 }
}

/// The text broken into lines no wider than `max`, at spaces; a word longer than a line is cut where the line is full.
fn wrap(text: &[u8], size: f32, bold: bool, max: f32) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut line: Vec<u8> = Vec::new();
    for word in text.split(|b| *b == b' ') {
        if !line.is_empty() && width(&line, size, bold) + width(b" ", size, bold) + width(word, size, bold) > max {
            lines.push(std::mem::take(&mut line));
        } else if !line.is_empty() {
            line.push(b' ');
        }
        for &b in word {
            if !line.is_empty() && width(&line, size, bold) + width(&[b], size, bold) > max {
                lines.push(std::mem::take(&mut line));
            }
            line.push(b);
        }
    }
    lines.push(line);
    lines
}

/// The page contents being drawn, top to bottom.
struct Pages {
    done: Vec<Vec<u8>>,
    page: Vec<u8>,
    y: f32,
}

impl Pages {
    /// Moves down by one line of this height, onto a new page when it does not fit.
    fn down(&mut self, height: f32) {
        if self.y - height < MARGIN {
            self.done.push(std::mem::take(&mut self.page));
            self.y = PAGE_H - MARGIN;
        }
        self.y -= height;
    }

    fn text(&mut self, bold: bool, size: f32, x: f32, text: &[u8]) {
        self.page.extend(format!("BT /F{} {size} Tf {x:.1} {:.1} Td (", if bold { 2 } else { 1 }, self.y).as_bytes());
        for &b in text {
            if matches!(b, b'(' | b')' | b'\\') {
                self.page.push(b'\\');
            }
            self.page.push(b);
        }
        self.page.extend(b") Tj ET\n");
    }

    /// Text at the right margin, on the current line.
    fn right(&mut self, size: f32, text: &str) {
        let text = encode(text);
        self.text(false, size, PAGE_W - MARGIN - width(&text, size, false), &text);
    }

    /// Text over as many lines as it needs, each line of the text starting a new one.
    fn lines(&mut self, bold: bool, size: f32, text: &str) {
        for part in text.lines() {
            for line in wrap(&encode(part.trim_end()), size, bold, PAGE_W - 2.0 * MARGIN) {
                self.down(size * 1.3);
                self.text(bold, size, MARGIN, &line);
            }
        }
    }

    fn rule(&mut self) {
        self.down(8.0);
        self.page.extend(format!("0.6 w {MARGIN} {y:.1} m {} {y:.1} l S\n", PAGE_W - MARGIN, y = self.y).as_bytes());
        self.down(4.0);
    }
}

/// "19 Dec 2026 at 09:18" on the office clock.
// shortcut: the office is in India (+05:30), as in fetch::clock
fn office_date(unix: i64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = mail_parser::DateTime::from_timestamp(unix + 19_800);
    format!("{} {} {} at {:02}:{:02}", t.day, MONTHS[(t.month as usize).clamp(1, 12) - 1], t.year, t.hour, t.minute)
}

/// The mail as Gmail prints it: "Gmail" and the mailbox, the subject, the sender and date, To and Cc, then the text.
pub fn pdf(mailbox: &str, mail: &Parsed) -> Vec<u8> {
    let mut pages = Pages { done: Vec::new(), page: Vec::new(), y: PAGE_H - MARGIN };
    pages.down(16.0);
    pages.text(true, 16.0, MARGIN, b"Gmail");
    pages.right(10.0, mailbox);
    pages.rule();
    pages.lines(true, 13.0, mail.subject.as_deref().unwrap_or("(no subject)"));
    pages.lines(false, 9.0, "1 message");
    pages.rule();
    pages.lines(true, 10.0, &mail.sender);
    if let Some(unix) = mail.sent_at {
        pages.right(9.0, &office_date(unix));
    }
    for (label, who) in [("To", &mail.to), ("Cc", &mail.cc)] {
        if !who.is_empty() {
            pages.lines(false, 9.0, &format!("{label}: {}", who.join(", ")));
        }
    }
    pages.down(8.0);
    pages.lines(false, 10.0, mail.body_text.as_deref().unwrap_or("").trim_end());
    pages.done.push(pages.page);

    // The file: catalog, page list, the two fonts, then a page and its contents for every page.
    let count = pages.done.len();
    let font = |name: &str| format!("<< /Type /Font /Subtype /Type1 /BaseFont /{name} /Encoding /WinAnsiEncoding >>").into_bytes();
    let kids: Vec<String> = (0..count).map(|i| format!("{} 0 R", 5 + 2 * i)).collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{}] /Count {count} >>", kids.join(" ")).into_bytes(),
        font("Helvetica"),
        font("Helvetica-Bold"),
    ];
    for (i, content) in pages.done.into_iter().enumerate() {
        objects.push(
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_W} {PAGE_H}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>", 6 + 2 * i)
                .into_bytes(),
        );
        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend(content);
        stream.extend(b"\nendstream");
        objects.push(stream);
    }
    let mut file = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(file.len());
        file.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        file.extend(object);
        file.extend(b"\nendobj\n");
    }
    let xref = file.len();
    file.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        file.extend(format!("{offset:010} 00000 n \n").as_bytes());
    }
    file.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn a_pdf_a_reader_can_open() {
        let raw = "From: Buyer <Buyer@Customer.in>\r\nTo: sales@us.com\r\nCc: boss@us.com\r\nSubject: Fwd: Budgetary offer (ACSR) for Pang – Leh\r\n\
            Date: Fri, 19 Dec 2026 09:18:00 +0530\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nDear Sir,\r\nRate ₹ 500 per km\r\n";
        let mail = crate::fetch::parse(raw.as_bytes()).unwrap();
        let file = pdf("laserentry.one@gmail.com", &mail);
        assert!(file.starts_with(b"%PDF-1.4\n") && file.ends_with(b"%%EOF\n"));
        // Every entry of the cross-reference table points at its object, as a reader looks them up.
        let text = String::from_utf8_lossy(&file);
        let table = text.split("xref\n").nth(1).unwrap();
        let offsets: Vec<usize> = table.lines().skip(2).take_while(|l| l.ends_with(" n ")).map(|l| l[..10].parse().unwrap()).collect();
        assert_eq!(offsets.len(), 6);
        for (i, at) in offsets.iter().enumerate() {
            assert!(file[*at..].starts_with(format!("{} 0 obj", i + 1).as_bytes()), "object {}", i + 1);
        }
        let startxref: usize = text.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
        assert!(file[startxref..].starts_with(b"xref"));
        // Brackets escaped, the dash as WinAnsi 0x96, the rupee sign spelled out; the header lines are there.
        assert!(find(&file, b"Fwd: Budgetary offer \\(ACSR\\) for Pang \x96 Leh"));
        assert!(find(&file, b"(Rate Rs. 500 per km)"));
        for line in [&b"(Gmail)"[..], b"(laserentry.one@gmail.com)", b"(buyer@customer.in)", b"(19 Dec 2026 at 09:18)", b"(To: sales@us.com)", b"(Cc: boss@us.com)"] {
            assert!(find(&file, line), "{}", String::from_utf8_lossy(line));
        }
    }

    #[test]
    fn long_mails_wrap_and_go_on_to_more_pages() {
        let body = format!("{}\r\n{}", "word ".repeat(400), "x".repeat(300));
        let raw = format!("From: a@b.in\r\nSubject: s\r\nContent-Type: text/plain\r\n\r\n{}", (0..60).map(|_| body.as_str()).collect::<Vec<_>>().join("\r\n"));
        let file = pdf("m@us.com", &crate::fetch::parse(raw.as_bytes()).unwrap());
        assert!(!find(&file, b"/Count 1 "));
        let max = PAGE_W - 2.0 * MARGIN;
        let lines = wrap(&encode(&body.replace("\r\n", " ")), 10.0, false, max);
        assert!(lines.iter().all(|line| width(line, 10.0, false) <= max));
        // Nothing is lost: the words and the long word are all still there.
        assert_eq!(lines.concat().iter().filter(|b| **b == b'x').count(), 300);
        assert_eq!(encode("a\u{200b}b\tc\u{0905}"), b"ab    c?");
    }
}
