//! Attachments to text, on this machine, so the LLM reads a few pages of text instead of whole files.

use calamine::Reader;

/// "pdf" or "excel" for a file that can be turned into text, by its name.
pub fn kind(filename: &str) -> Option<&'static str> {
    let name = filename.to_ascii_lowercase();
    if name.ends_with(".pdf") {
        Some("pdf")
    } else if [".xlsx", ".xlsm", ".xls"].iter().any(|ext| name.ends_with(ext)) {
        Some("excel")
    } else {
        None
    }
}

/// The text of a PDF (with page marks) or an Excel file (one table per sheet), or why there is none.
pub fn to_text(kind: &str, data: &[u8]) -> Result<String, String> {
    // The PDF library can panic on an unusual file; one bad attachment must not stop the engine.
    // shortcut: no time limit on a conversion (a 180-page file takes 0.2 s); run it in a child process if a file ever hangs
    let made = std::panic::catch_unwind(|| if kind == "pdf" { pdf(data) } else { excel(data) });
    let mut text = made.map_err(|_| "the file could not be read".to_string())??;
    // Postgres and the API both refuse NUL characters.
    text.retain(|c| c != '\0');
    Ok(text)
}

fn pdf(data: &[u8]) -> Result<String, String> {
    let pages = pdf_extract::extract_text_from_mem_by_pages(data).map_err(|e| format!("the PDF could not be read: {e}"))?;
    let mut text = String::new();
    for (number, page) in pages.iter().enumerate() {
        text += &format!("[page {}]\n", number + 1);
        // The library pads with blank lines and spaces; they would be paid for as tokens.
        for line in page.lines().map(str::trim).filter(|line| !line.is_empty()) {
            text += &line.split_whitespace().collect::<Vec<_>>().join(" ");
            text.push('\n');
        }
    }
    if text.chars().filter(|c| c.is_alphanumeric()).count() < 100 + 10 * pages.len() {
        return Err("scanned PDF, no text inside".into());
    }
    Ok(text)
}


fn excel(data: &[u8]) -> Result<String, String> {
    let mut book = calamine::open_workbook_auto_from_rs(std::io::Cursor::new(data.to_vec())).map_err(|e| format!("the Excel file could not be read: {e}"))?;
    let mut text = String::new();
    for (name, sheet) in book.worksheets() {
        text += &format!("## Sheet: {name}\n");
        for row in sheet.rows() {
            let cells: Vec<String> = row.iter().map(|cell| cell.to_string().replace('|', "/").replace('\n', " ")).collect();
            if cells.iter().any(|cell| !cell.trim().is_empty()) {
                text += &format!("| {} |\n", cells.join(" | "));
            }
        }
    }
    Ok(text)
}

/// One attachment as it goes to the LLM: its name and the text that is sent this time.
pub struct Shown {
    pub name: String,
    pub text: String,
}

const BLOCK_CHARS: usize = 3000;
/// Words that mark a list of items to quote. The first row is worth more: it names quantities, not only products.
const ITEM_WORDS: [(&str, usize); 2] = [
    ("qty quantity uom boq schedule price unit", 5),
    ("sq.mm sqmm mm2 core kv cable conductor mtr metre meter km", 1),
];

fn score(block: &str) -> usize {
    let block = block.to_ascii_lowercase();
    ITEM_WORDS.iter().map(|(words, weight)| words.split(' ').map(|word| block.matches(word).count()).sum::<usize>() * weight).sum()
}

/// Cuts a text into pieces of about `BLOCK_CHARS`, on line ends.
fn blocks(text: &str) -> Vec<&str> {
    let mut list = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        if end - start + line.len() > BLOCK_CHARS && end > start {
            list.push(&text[start..end]);
            start = end;
        }
        end += line.len();
    }
    if end > start {
        list.push(&text[start..end]);
    }
    list
}

/// The attachment text of one mail, given out in parts, so the LLM can stop reading once it has what it needs.
pub struct Parts {
    /// (name, text) of every file.
    files: Vec<(String, String)>,
    /// Per file and block: already given.
    given: Vec<Vec<bool>>,
}

impl Parts {
    pub fn new(files: Vec<(String, String)>) -> Parts {
        let given = files.iter().map(|(_, text)| vec![false; blocks(text).len()]).collect();
        Parts { files, given }
    }

    /// The next part, of about `max_chars`: the start of every file first, then the blocks that look most like an item list.
    /// When all the files fit in the first part they are given whole. Empty when nothing worth reading is left.
    pub fn next(&mut self, max_chars: usize) -> Vec<Shown> {
        let cut: Vec<Vec<&str>> = self.files.iter().map(|(_, text)| blocks(text)).collect();
        let total: usize = self.files.iter().map(|(_, text)| text.len()).sum();
        let whole = total <= max_chars && self.given.iter().flatten().all(|given| !given);
        let mut rest: Vec<(usize, usize, usize)> = Vec::new();
        for (f, file) in cut.iter().enumerate() {
            for (b, block) in file.iter().enumerate().filter(|(b, _)| !self.given[f][*b]) {
                let points = if b == 0 || whole { usize::MAX } else { score(block) };
                if points > 0 {
                    rest.push((points, f, b));
                }
            }
        }
        // Best first; equal blocks keep their order in the mail.
        rest.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut now: Vec<Vec<bool>> = cut.iter().map(|file| vec![false; file.len()]).collect();
        let mut used = 0;
        for (_, f, b) in rest {
            // One block always goes out, also when it alone is longer than the limit.
            if used == 0 || used + cut[f][b].len() <= max_chars {
                now[f][b] = true;
                self.given[f][b] = true;
                used += cut[f][b].len();
            }
        }

        let mut shown = Vec::new();
        for (f, (name, _)) in self.files.iter().enumerate() {
            if !now[f].contains(&true) {
                continue;
            }
            let mut text = String::new();
            let mut skipped = 0;
            for (block, &goes) in cut[f].iter().zip(&now[f]) {
                if goes {
                    if skipped > 0 {
                        text += &format!("[... {skipped} characters left out here ...]\n");
                        skipped = 0;
                    }
                    text += block;
                } else {
                    skipped += block.len();
                }
            }
            if skipped > 0 {
                text += &format!("[... {skipped} characters left out here ...]\n");
            }
            shown.push(Shown { name: name.clone(), text });
        }
        shown
    }

    /// Whether `next` would still give something.
    pub fn has_more(&self) -> bool {
        let offered = |((_, text), given): (&(String, String), &Vec<bool>)| blocks(text).iter().zip(given).enumerate().any(|(b, (block, given))| !given && (b == 0 || score(block) > 0));
        self.files.iter().zip(&self.given).any(offered)
    }

    /// "name (N of M characters sent, ...)" for every file that was not given in full.
    pub fn left_out(&self) -> Vec<String> {
        let unsent = |((name, text), given): (&(String, String), &Vec<bool>)| {
            let sent: usize = blocks(text).iter().zip(given).filter(|(_, given)| **given).map(|(block, _)| block.len()).sum();
            (sent < text.len()).then(|| format!("{name} ({sent} of {} characters sent, the rest was not needed or left out to save cost)", text.len()))
        };
        self.files.iter().zip(&self.given).filter_map(unsent).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_kinds() {
        assert_eq!(kind("BOQ.PDF"), Some("pdf"));
        assert_eq!(kind("items.xlsx"), Some("excel"));
        assert_eq!(kind("old.xls"), Some("excel"));
        assert_eq!(kind("letter.docx"), None);
        assert_eq!(kind("photo.jpg"), None);
    }

    #[test]
    fn broken_files_give_a_reason_not_a_crash() {
        assert!(to_text("pdf", b"this is not a pdf").is_err());
        assert!(to_text("excel", b"this is not a workbook").is_err());
    }

    #[test]
    fn short_mail_is_sent_whole() {
        let mut parts = Parts::new(vec![("a.pdf".into(), "one\ntwo\n".into())]);
        let shown = parts.next(100);
        assert_eq!(shown[0].text, "one\ntwo\n");
        // Everything was given: no second part, nothing left out.
        assert!(parts.next(100).is_empty());
        assert!(parts.left_out().is_empty());
    }

    #[test]
    fn long_mail_keeps_starts_and_item_parts() {
        let filler = "General conditions of contract apply to this work.\n".repeat(70); // about 3,500 characters
        let items = "Sl No  Description  Qty  UOM\n1  33kV 3C 300 sqmm cable  2500  Mtr\n";
        // file 1: start, filler, item list, filler; file 2: only filler
        let one = format!("TENDER 55\n{filler}{filler}{items}{filler}{filler}");
        let two = format!("ANNEXURE\n{filler}{filler}{filler}");
        let total = one.len() + two.len();
        let mut parts = Parts::new(vec![("tender.pdf".into(), one), ("annex.pdf".into(), two)]);
        // Before the first part nothing was sent, which is also what a mail says whose files were never needed.
        assert!(parts.left_out()[0].starts_with("tender.pdf (0 of "));
        let shown = parts.next(10_000);

        assert!(shown[0].text.starts_with("TENDER 55"), "the start of each file stays");
        assert!(shown[1].text.starts_with("ANNEXURE"));
        assert!(shown[0].text.contains("33kV 3C 300 sqmm cable  2500  Mtr"), "the item list stays");
        assert!(shown[0].text.contains("characters left out here"));
        let sent: usize = shown.iter().map(|s| s.text.len()).sum();
        assert!(sent < 11_000 && sent < total, "sent {sent} of {total}");

        // Filler without item words is never sent, so after the starts and the item block nothing is left to give.
        assert!(parts.next(10_000).is_empty());
        assert_eq!(parts.left_out().len(), 2);
        assert!(parts.left_out()[1].starts_with("annex.pdf (") && parts.left_out()[1].contains("characters sent"));
    }

    #[test]
    fn parts_follow_the_item_blocks() {
        // 30 blocks that all look like item lists: each part takes the next ones, in order, until none is left.
        let line = "33kV cable qty 2500 mtr as per schedule of quantity and price\n";
        let text = line.repeat(1500); // about 90,000 characters
        let mut parts = Parts::new(vec![("boq.pdf".into(), text.clone())]);
        let mut sent = 0;
        let mut rounds = 0;
        while let Some(part) = Some(parts.next(20_000)).filter(|part| !part.is_empty()) {
            let own: usize = part[0].text.lines().filter(|l| !l.starts_with("[...")).map(|l| l.len() + 1).sum();
            assert!(own <= 20_000, "{own}");
            sent += own;
            rounds += 1;
        }
        assert_eq!(sent, text.len());
        assert!((5..=6).contains(&rounds), "{rounds} rounds");
        assert!(parts.left_out().is_empty());
    }
}
