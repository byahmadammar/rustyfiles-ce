//! The writers of the table converter (`table`): a sheet or a workbook as CSV/TSV, JSON, an HTML table, a Markdown table, XLSX or ODS.

use anyhow::{Result, bail};

use crate::table::{Cell, Sheet, Workbook};

/// CSV (`sep` a comma or a semicolon) or TSV (`sep` a tab), UTF-8 with its mark (so that Excel reads Turkish letters right) and Windows
/// line ends. A field is quoted when it must be, and when it is text that a reader would take for a number, a date or a truth value
/// (`"007"` stays text for the next conversion).
pub fn csv(sheet: &Sheet, sep: char) -> Vec<u8> {
    let width = sheet.width();
    let mut out = String::from('\u{feff}');
    for row in &sheet.rows {
        for i in 0..width {
            if i > 0 {
                out.push(sep);
            }
            let Some(cell) = row.get(i) else { continue };
            let text = cell.text();
            let looks_typed = matches!(cell, Cell::Text(t) if !matches!(Cell::infer(t, false), Cell::Text(_)) || !matches!(Cell::infer(t, true), Cell::Text(_)));
            if looks_typed
                || text.contains([sep, '"', '\r', '\n'])
                || text.starts_with(' ')
                || text.ends_with(' ')
            {
                out.push('"');
                out.push_str(&text.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(&text);
            }
        }
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// A JSON array of objects: the first row's cells are the keys (an empty or repeated one is made `column N` / `name (2)`), every
/// other row an object. Numbers, truth values and null stay what they are; a date is its ISO text.
pub fn json(sheet: &Sheet, compact: bool) -> Vec<u8> {
    let width = sheet.width();
    let mut keys: Vec<String> = Vec::with_capacity(width);
    let mut used = std::collections::HashSet::new();
    for i in 0..width {
        let mut key = sheet
            .rows
            .first()
            .and_then(|r| r.get(i))
            .map(Cell::text)
            .unwrap_or_default();
        if key.is_empty() {
            key = format!("column {}", i + 1);
        }
        let base = key.clone();
        let mut n = 2;
        while !used.insert(key.clone()) {
            key = format!("{base} ({n})");
            n += 1;
        }
        keys.push(key);
    }
    let value = |c: &Cell| -> String {
        match c {
            Cell::Empty => "null".into(),
            Cell::Text(s) => serde_json::to_string(s).unwrap_or_default(),
            Cell::Int(i) => i.to_string(),
            Cell::Number(n) => serde_json::Number::from_f64(*n)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "null".into()),
            Cell::Bool(b) => b.to_string(),
            Cell::Date(d) => format!("\"{}\"", d.iso('T')),
        }
    };
    let quoted_keys: Vec<String> = keys
        .iter()
        .map(|k| serde_json::to_string(k).unwrap_or_default())
        .collect();
    let rows = sheet.rows.iter().skip(1);
    let mut out = String::new();
    let (nl, ind1, ind2) = if compact {
        ("", "", "")
    } else {
        ("\n", "  ", "    ")
    };
    out.push('[');
    out.push_str(nl);
    let mut first = true;
    for row in rows {
        if !first {
            out.push(',');
            out.push_str(nl);
        }
        first = false;
        out.push_str(ind1);
        out.push('{');
        out.push_str(nl);
        for (i, key) in quoted_keys.iter().enumerate() {
            if i > 0 {
                out.push(',');
                out.push_str(nl);
            }
            out.push_str(ind2);
            out.push_str(key);
            out.push_str(if compact { ":" } else { ": " });
            out.push_str(&row.get(i).map(&value).unwrap_or_else(|| "null".into()));
        }
        out.push_str(nl);
        out.push_str(ind1);
        out.push('}');
    }
    out.push_str(nl);
    out.push(']');
    out.push_str(nl);
    out.into_bytes()
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => {}
            '\n' => out.push_str("<br>"),
            c => out.push(c),
        }
    }
    out
}

/// A whole HTML page with the sheet as a table: the first row is the header, numbers sit to the right.
pub fn html(sheet: &Sheet, title: &str) -> Vec<u8> {
    let width = sheet.width();
    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str(&format!("<title>{}</title>\n", html_escape(title)));
    out.push_str("<style>\nbody { font-family: system-ui, sans-serif; margin: 2rem; }\ntable { border-collapse: collapse; }\nth, td { border: 1px solid #ccc; padding: 4px 10px; text-align: left; vertical-align: top; }\nth { background: #f3f3f3; }\ntd.num { text-align: right; }\n</style>\n</head>\n<body>\n<table>\n");
    for (r, row) in sheet.rows.iter().enumerate() {
        if r == 0 {
            out.push_str("<thead>\n");
        } else if r == 1 {
            out.push_str("<tbody>\n");
        }
        out.push_str("<tr>");
        for i in 0..width {
            let cell = row.get(i).unwrap_or(&Cell::Empty);
            let text = html_escape(&cell.text());
            if r == 0 {
                out.push_str(&format!("<th>{text}</th>"));
            } else if cell.is_number() {
                out.push_str(&format!("<td class=\"num\">{text}</td>"));
            } else {
                out.push_str(&format!("<td>{text}</td>"));
            }
        }
        out.push_str("</tr>\n");
        if r == 0 {
            out.push_str("</thead>\n");
        }
    }
    if sheet.rows.len() > 1 {
        out.push_str("</tbody>\n");
    }
    out.push_str("</table>\n</body>\n</html>\n");
    out.into_bytes()
}

/// A GitHub-flavoured Markdown table: the first row is the header, a column of numbers is aligned right.
pub fn markdown(sheet: &Sheet) -> Vec<u8> {
    let width = sheet.width().max(1);
    let cell = |c: &Cell| -> String {
        let mut s = String::new();
        for ch in c.text().chars() {
            match ch {
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~' | '&' => {
                    s.push('\\');
                    s.push(ch);
                }
                '\r' => {}
                '\n' => s.push_str("<br>"),
                ch => s.push(ch),
            }
        }
        s
    };
    let line = |row: &[Cell]| -> String {
        let cells: Vec<String> = (0..width)
            .map(|i| row.get(i).map(&cell).unwrap_or_default())
            .collect();
        format!("| {} |\n", cells.join(" | "))
    };
    let mut out = String::new();
    let empty: Vec<Cell> = Vec::new();
    out.push_str(&line(sheet.rows.first().unwrap_or(&empty)));
    let aligns: Vec<&str> = (0..width)
        .map(|i| {
            let body: Vec<&Cell> = sheet
                .rows
                .iter()
                .skip(1)
                .filter_map(|r| r.get(i))
                .filter(|c| !c.is_empty())
                .collect();
            if !body.is_empty() && body.iter().all(|c| c.is_number()) {
                "---:"
            } else {
                "---"
            }
        })
        .collect();
    out.push_str(&format!("| {} |\n", aligns.join(" | ")));
    for row in sheet.rows.iter().skip(1) {
        out.push_str(&line(row));
    }
    out.into_bytes()
}

/// Names for the sheets of a workbook that Excel takes: at most 31 characters, none of `[]:*?/\`, no apostrophe at either end,
/// not empty, and each one different from the others (without regard to case).
fn sheet_names(sheets: &[Sheet]) -> Vec<String> {
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    sheets
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let clean: String = s
                .name
                .chars()
                .map(|c| {
                    if "[]:*?/\\".contains(c) || c.is_control() {
                        '_'
                    } else {
                        c
                    }
                })
                .collect();
            let clean = clean.trim_matches('\'').trim();
            let base: String = if clean.is_empty() || clean.eq_ignore_ascii_case("history") {
                format!("Sheet{}", i + 1)
            } else {
                clean.chars().take(31).collect()
            };
            let mut name = base.clone();
            let mut n = 2;
            while !used.insert(name.to_lowercase()) {
                let tail = format!(" ({n})");
                name = format!(
                    "{}{tail}",
                    base.chars()
                        .take(31 - tail.chars().count())
                        .collect::<String>()
                );
                n += 1;
            }
            name
        })
        .collect()
}

/// The workbook as an XLSX file. Dates are real dates (shown as `yyyy-mm-dd` or with the time), numbers are numbers.
pub fn xlsx(workbook: &Workbook) -> Result<Vec<u8>> {
    use rust_xlsxwriter::{ExcelDateTime, Format, Workbook as Book};
    let mut book = Book::new();
    let date = Format::new().set_num_format("yyyy-mm-dd");
    let date_time = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
    let names = sheet_names(workbook);
    for (sheet, name) in workbook.iter().zip(&names) {
        anyhow::ensure!(
            sheet.rows.len() <= 1_048_576 && sheet.width() <= 16_384,
            "{name}: more rows or columns than an Excel sheet holds"
        );
        let ws = book.add_worksheet();
        ws.set_name(name)?;
        for (r, row) in sheet.rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate() {
                let (r, c) = (r as u32, c as u16);
                match cell {
                    Cell::Empty => {}
                    Cell::Text(s) => {
                        anyhow::ensure!(
                            s.chars().count() <= 32_767,
                            "{name}: a cell is longer than Excel allows (32767 characters)"
                        );
                        ws.write_string(r, c, s)?;
                    }
                    // (Excel keeps 15 digits: a longer whole number would be cut, so it goes in as the text it is)
                    Cell::Int(i) if i.unsigned_abs() > 999_999_999_999_999 => {
                        ws.write_string(r, c, i.to_string())?;
                    }
                    Cell::Int(i) => {
                        ws.write_number(r, c, *i as f64)?;
                    }
                    Cell::Number(n) => {
                        ws.write_number(r, c, *n)?;
                    }
                    Cell::Bool(b) => {
                        ws.write_boolean(r, c, *b)?;
                    }
                    Cell::Date(d) => {
                        let made = ExcelDateTime::from_ymd(d.year, d.month, d.day).and_then(|x| {
                            if d.time {
                                x.and_hms(d.hour as u16, d.minute, d.second)
                            } else {
                                Ok(x)
                            }
                        });
                        match made {
                            Ok(x) => {
                                ws.write_datetime_with_format(
                                    r,
                                    c,
                                    &x,
                                    if d.time { &date_time } else { &date },
                                )?;
                            }
                            Err(_) => {
                                ws.write_string(r, c, d.iso(' '))?;
                            }
                        }
                    }
                }
            }
        }
        // (fitting every column reads every cell once more: only for the sheets that are not huge)
        if sheet.rows.len() * sheet.width().max(1) <= 200_000 {
            ws.set_autofit_max_width(60).autofit();
        }
    }
    if workbook.is_empty() {
        bail!("no sheet to write");
    }
    Ok(book.save_to_buffer()?)
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // (a control character is not allowed in XML at all)
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

/// Text for a `text:p`: a run of spaces and a tab are written the way ODS keeps them.
fn ods_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\t' => {
                out.push_str("<text:tab/>");
                i += 1;
            }
            ' ' => {
                let run = chars[i..].iter().take_while(|&&c| c == ' ').count();
                // (one space between words is plain; any other run, or a space at the start, is counted)
                if run == 1 && i > 0 {
                    out.push(' ');
                } else {
                    out.push_str(&format!("<text:s text:c=\"{run}\"/>"));
                }
                i += run;
            }
            c => {
                out.push_str(&xml_escape(&c.to_string()));
                i += 1;
            }
        }
    }
    out
}

fn ods_cell(cell: &Cell, out: &mut String) {
    let paragraphs = |text: &str| -> String {
        text.split('\n')
            .map(|l| format!("<text:p>{}</text:p>", ods_text(l.trim_end_matches('\r'))))
            .collect()
    };
    match cell {
        Cell::Empty => out.push_str("<table:table-cell/>"),
        Cell::Text(s) => out.push_str(&format!("<table:table-cell office:value-type=\"string\" calcext:value-type=\"string\">{}</table:table-cell>", paragraphs(s))),
        Cell::Int(_) | Cell::Number(_) => {
            let v = cell.text();
            out.push_str(&format!("<table:table-cell office:value-type=\"float\" office:value=\"{v}\" calcext:value-type=\"float\"><text:p>{v}</text:p></table:table-cell>"));
        }
        Cell::Bool(b) => {
            out.push_str(&format!("<table:table-cell office:value-type=\"boolean\" office:boolean-value=\"{b}\" calcext:value-type=\"boolean\"><text:p>{}</text:p></table:table-cell>", if *b { "TRUE" } else { "FALSE" }));
        }
        Cell::Date(d) => {
            let style = if d.time { "ce-datetime" } else { "ce-date" };
            out.push_str(&format!(
                "<table:table-cell table:style-name=\"{style}\" office:value-type=\"date\" office:date-value=\"{}\" calcext:value-type=\"date\"><text:p>{}</text:p></table:table-cell>",
                d.iso('T'),
                d.iso(' ')
            ));
        }
    }
}

const ODS_NS: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:number=\"urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:calcext=\"urn:org:documentfoundation:names:experimental:calc:xmlns:calcext:1.0\"";

/// The workbook as an ODS file (a zip of XML: the mimetype stored first, a manifest, the content).
pub fn ods(workbook: &Workbook) -> Result<Vec<u8>> {
    use std::io::Write;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
    if workbook.is_empty() {
        bail!("no sheet to write");
    }
    let names = sheet_names(workbook);
    let mut content = String::new();
    content.push_str(&format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<office:document-content {ODS_NS} office:version=\"1.3\">\n"));
    content.push_str("<office:automatic-styles>\n");
    content.push_str("<number:date-style style:name=\"N-date\"><number:year number:style=\"long\"/><number:text>-</number:text><number:month number:style=\"long\"/><number:text>-</number:text><number:day number:style=\"long\"/></number:date-style>\n");
    content.push_str("<number:date-style style:name=\"N-datetime\"><number:year number:style=\"long\"/><number:text>-</number:text><number:month number:style=\"long\"/><number:text>-</number:text><number:day number:style=\"long\"/><number:text> </number:text><number:hours number:style=\"long\"/><number:text>:</number:text><number:minutes number:style=\"long\"/><number:text>:</number:text><number:seconds number:style=\"long\"/></number:date-style>\n");
    content.push_str("<style:style style:name=\"ce-date\" style:family=\"table-cell\" style:data-style-name=\"N-date\"/>\n");
    content.push_str("<style:style style:name=\"ce-datetime\" style:family=\"table-cell\" style:data-style-name=\"N-datetime\"/>\n");
    content.push_str("</office:automatic-styles>\n<office:body><office:spreadsheet>\n");
    for (sheet, name) in workbook.iter().zip(&names) {
        let width = sheet.width().max(1);
        content.push_str(&format!("<table:table table:name=\"{}\"><table:table-column table:number-columns-repeated=\"{width}\"/>\n", xml_escape(name)));
        if sheet.rows.is_empty() {
            content.push_str("<table:table-row><table:table-cell/></table:table-row>\n");
        }
        for row in &sheet.rows {
            content.push_str("<table:table-row>");
            for i in 0..width {
                ods_cell(row.get(i).unwrap_or(&Cell::Empty), &mut content);
            }
            content.push_str("</table:table-row>\n");
        }
        content.push_str("</table:table>\n");
    }
    content.push_str("</office:spreadsheet></office:body></office:document-content>\n");
    let manifest = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\">\n<manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" manifest:media-type=\"application/vnd.oasis.opendocument.spreadsheet\"/>\n<manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\n</manifest:manifest>\n";
    let mut zip = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    // (the mimetype first and stored, as the standard asks: programs sniff the type from the first bytes)
    zip.start_file(
        "mimetype",
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
    )?;
    zip.write_all(b"application/vnd.oasis.opendocument.spreadsheet")?;
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file("META-INF/manifest.xml", deflated)?;
    zip.write_all(manifest.as_bytes())?;
    zip.start_file("content.xml", deflated)?;
    zip.write_all(content.as_bytes())?;
    Ok(zip.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(rows: Vec<Vec<Cell>>) -> Sheet {
        Sheet {
            name: "S".into(),
            rows,
        }
    }

    fn t(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    #[test]
    fn csv_quotes_what_it_must() {
        let s = sheet(vec![
            vec![
                t("a,b"),
                t("007"),
                t("say \"x\""),
                t("ç"),
                Cell::Number(2.5),
            ],
            vec![Cell::Empty, t("plain")],
        ]);
        let out = String::from_utf8(csv(&s, ',')).unwrap();
        assert_eq!(
            out,
            "\u{feff}\"a,b\",007,\"say \"\"x\"\"\",ç,2.5\r\n,plain,,,\r\n"
        );
        assert!(csv(&s, '\t').starts_with(&[0xEF, 0xBB, 0xBF]));
        let typed = sheet(vec![vec![t("123"), t("2024-01-01"), t("true")]]);
        assert_eq!(
            String::from_utf8(csv(&typed, ',')).unwrap(),
            "\u{feff}\"123\",\"2024-01-01\",\"true\"\r\n"
        );
    }

    #[test]
    fn json_is_a_list_of_objects() {
        let s = sheet(vec![
            vec![t("name"), t(""), t("name")],
            vec![t("a"), Cell::Int(1), Cell::Bool(true)],
            vec![Cell::Empty, Cell::Number(1.5)],
        ]);
        let v: serde_json::Value = serde_json::from_slice(&json(&s, false)).unwrap();
        assert_eq!(
            v,
            serde_json::json!([{"name": "a", "column 2": 1, "name (2)": true}, {"name": null, "column 2": 1.5, "name (2)": null}])
        );
        assert_eq!(
            json(&s, true).iter().filter(|&&b| b == b'\n').count(),
            0,
            "compact: one line"
        );
    }

    #[test]
    fn html_and_markdown_tables_escape_their_cells() {
        let s = sheet(vec![
            vec![t("Name"), t("Qty")],
            vec![t("a|b <i>\nnext"), Cell::Int(3)],
            vec![t("x"), Cell::Int(4)],
        ]);
        let h = String::from_utf8(html(&s, "T & co")).unwrap();
        assert!(h.contains("<title>T &amp; co</title>"));
        assert!(h.contains("<th>Name</th><th>Qty</th>"));
        assert!(h.contains("<td>a|b &lt;i&gt;<br>next</td><td class=\"num\">3</td>"));
        let m = String::from_utf8(markdown(&s)).unwrap();
        assert_eq!(
            m,
            "| Name | Qty |\n| --- | ---: |\n| a\\|b \\<i\\><br>next | 3 |\n| x | 4 |\n"
        );
    }

    #[test]
    fn sheet_names_are_ones_excel_takes() {
        let named = |n: &str| Sheet {
            name: n.into(),
            rows: vec![],
        };
        let got = sheet_names(&[
            named("a/b"),
            named("A_B"),
            named(""),
            named("History"),
            named(&"x".repeat(40)),
            named("'q'"),
        ]);
        assert_eq!(got[0], "a_b");
        assert_eq!(got[1], "A_B (2)");
        assert_eq!(got[2], "Sheet3");
        assert_eq!(got[3], "Sheet4");
        assert_eq!(got[4].chars().count(), 31);
        assert_eq!(got[5], "q");
    }

    #[test]
    fn ods_text_keeps_spaces_and_escapes() {
        assert_eq!(ods_text("a  b <c>"), "a<text:s text:c=\"2\"/>b &lt;c&gt;");
        assert_eq!(ods_text(" x"), "<text:s text:c=\"1\"/>x");
        assert_eq!(ods_text("a\tb"), "a<text:tab/>b");
    }
}
