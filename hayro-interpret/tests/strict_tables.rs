//! Differential checks for positioned table text.
mod common;

use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, RectExt, RenderContent, SoftMask, interpret_page,
};
use hayro_syntax::hash::Set;
use kurbo::{Affine, BezPath, Point, Rect};
use std::path::PathBuf;

#[derive(Debug)]
struct Cell {
    text: String,
    x: f64,
    y: f64,
    height: f64,
}

#[derive(Default)]
struct Text {
    cells: Vec<Cell>,
    paints: usize,
}

impl<'a> Device<'a> for Text {
    fn observe_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, transform: Affine) {
        let mut text = String::new();
        let mut bounds = None::<Rect>;
        let mut height = 0.0_f64;
        for g in run.glyphs() {
            match g.as_unicode() {
                Some(BfString::Char(c)) => text.push(c),
                Some(BfString::String(s)) => text.push_str(&s),
                None => continue,
            }
            let m = transform * g.transform();
            let start = m * Point::ORIGIN;
            let advance = match &**g {
                Glyph::Outline(g) => g.advance_width(),
                Glyph::Type3(g) => g.advance_width(),
            }
            .unwrap_or_default();
            let end = m * Point::new(f64::from(advance), 0.);
            let rect = Rect::from_points(start, end);
            bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
            height = height.max(start.distance(m * Point::new(0., 1000.)));
        }
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(b) = bounds
            && !text.is_empty()
        {
            self.cells.push(Cell {
                text,
                x: b.center().x,
                y: b.center().y,
                height,
            });
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {
        self.paints += 1;
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

#[test]
fn observes_each_painted_text_run_once() {
    let source = common::one_page(
        100,
        "/Resources << /Font << /F 5 0 R >> >> /Contents 4 0 R",
        vec![
            common::stream(
                "",
                b"q 2 0 0 2 5 6 cm BT /F 10 Tf 10 20 Td (123) Tj \
                  3 Tr (OCR) Tj 7 Tr (clip) Tj 2 Tr (456) Tj ET Q",
            ),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ],
    );
    let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
    let mut device = Text::default();
    common::interpret_first_page(&pdf, InterpreterSettings::default(), &mut device);
    assert_eq!(device.paints, 5);
    assert_eq!(
        device
            .cells
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        ["123", "456"]
    );
    assert_eq!(device.cells[0].y, 46.);
    assert!(evidence.snapshot().is_empty(), "{:?}", evidence.snapshot());
}

struct Line {
    page: usize,
    row: usize,
    cells: Vec<Cell>,
}
impl Line {
    fn texts(&self) -> Vec<&str> {
        self.cells.iter().map(|c| c.text.as_str()).collect()
    }
    fn pairs(&self) -> Vec<usize> {
        let axis = |c: &Cell| {
            c.text
                .replace(' ', "")
                .to_uppercase()
                .replace('Х', "X")
                .replace('У', "Y")
        };
        self.cells
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| axis(&pair[0]) == "X" && axis(&pair[1]) == "Y")
            .map(|(i, _)| i)
            .collect()
    }
}

fn lines(data: Vec<u8>) -> Result<Vec<Line>, String> {
    let (pdf, evidence) = Pdf::with_evidence(data, "").map_err(|e| e.to_string())?;
    pdf.check_text_resources().map_err(|e| format!("{e:?}"))?;
    let cache = InterpreterCache::new();
    let mut lines = Vec::<Line>::new();
    for (number, page) in pdf.pages().iter().enumerate() {
        let settings = InterpreterSettings {
            render_content: RenderContent::PAGE,
            ..InterpreterSettings::default()
        };
        let mut context = Context::new(
            Affine::new(page.initial_transform(false).as_coeffs()),
            page.crop_box().to_kurbo(),
            &cache,
            pdf.xref(),
            settings,
        );
        let mut text = Text::default();
        interpret_page(page, &mut context, &mut text);
        let issues = evidence.snapshot();
        if !issues.is_empty() {
            return Err(format!("page {}: {issues:?}", number + 1));
        }
        if text.cells.is_empty() {
            return Err("page without text".into());
        }
        let mut heights: Vec<_> = text.cells.iter().map(|c| c.height).collect();
        heights.sort_by(f64::total_cmp);
        let tolerance = heights[heights.len() / 2] / 2.;
        text.cells.sort_by(|a, b| b.y.total_cmp(&a.y));
        let mut first = f64::INFINITY;
        let page_start = lines.len();
        for cell in text.cells {
            if first - cell.y > tolerance {
                lines.push(Line {
                    page: number,
                    row: lines.len() - page_start + 1,
                    cells: vec![],
                });
                first = cell.y;
            }
            lines.last_mut().unwrap().cells.push(cell);
        }
    }
    for line in &mut lines {
        line.cells.sort_by(|a, b| a.x.total_cmp(&b.x));
    }
    Ok(lines)
}

#[derive(Copy, Clone)]
enum Column {
    Name,
    Number,
    X(usize),
    Y(usize),
}
fn columns(lines: &[Line], head: usize) -> Result<(Vec<(f64, Column)>, usize), String> {
    let block = &lines[head.saturating_sub(3)..=head];
    let find = |key: &str| {
        block
            .iter()
            .rev()
            .filter(|l| l.page == lines[head].page)
            .flat_map(|l| &l.cells)
            .find(|c| c.text.to_lowercase().contains(key))
    };
    let name = find("наимен")
        .or_else(|| find("№"))
        .ok_or("missing name column")?;
    let mut places = vec![(name.x, Column::Name)];
    if !name.text.contains('№')
        && let Some(n) = find("№")
    {
        places.push((n.x, Column::Number));
    }
    let pairs = lines[head].pairs();
    let chosen = if pairs.len() == 1 {
        0
    } else {
        let labels = block
            .iter()
            .rev()
            .map(|line| {
                line.cells
                    .iter()
                    .filter(|c| c.text.to_lowercase().contains("координат"))
                    .collect::<Vec<_>>()
            })
            .find(|labels| labels.len() == pairs.len())
            .ok_or("missing labels")?;
        let mut built = labels
            .iter()
            .enumerate()
            .filter(|(_, c)| c.text.to_lowercase().contains("фактич"));
        let i = built.next().ok_or("ambiguous columns")?.0;
        if built.next().is_some() {
            return Err("ambiguous columns".into());
        }
        i
    };
    for (i, pair) in pairs.into_iter().enumerate() {
        places.extend([
            (lines[head].cells[pair].x, Column::X(i)),
            (lines[head].cells[pair + 1].x, Column::Y(i)),
        ]);
    }
    Ok((places, chosen))
}

fn number(text: &str) -> Option<f64> {
    let number = text.replace(' ', "").replace(',', ".");
    let digits = number.trim_start_matches(['-', '+']);
    let decimal = digits.split_once('.').unwrap_or((digits, "0"));
    if ![decimal.0, decimal.1]
        .iter()
        .all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    number.parse::<f64>().ok().filter(|n| n.is_finite())
}

#[derive(Debug)]
struct TableRow {
    name: String,
    x: f64,
    y: f64,
    source: String,
}
fn table(data: Vec<u8>) -> Result<Vec<TableRow>, String> {
    let lines = lines(data)?;
    let head = lines
        .iter()
        .position(|l| !l.pairs().is_empty())
        .ok_or("missing header")?;
    let printed: Vec<_> = lines[..=head]
        .iter()
        .filter(|l| l.page == lines[head].page)
        .map(Line::texts)
        .collect();
    let (mut places, chosen) = columns(&lines, head)?;
    let mut points = vec![];
    let mut names = Set::default();
    let mut i = head + 1;
    while i < lines.len() {
        let line = &lines[i];
        if line.page != lines[i - 1].page {
            let repeated = (i..lines.len())
                .take_while(|&j| lines[j].page == line.page && printed.contains(&lines[j].texts()))
                .find(|&j| lines[j].texts() == printed[printed.len() - 1]);
            if let Some(header) = repeated {
                places = columns(&lines, header)?.0;
                i = header + 1;
                continue;
            }
        }
        if !line.pairs().is_empty() {
            return Err("second header".into());
        }
        let mut used = Set::default();
        let (mut name, mut x, mut y) = (None, None, None);
        for c in &line.cells {
            let (index, (_, role)) = places
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| (a.0 - c.x).abs().total_cmp(&(b.0 - c.x).abs()))
                .unwrap();
            if !used.insert(index) {
                return Err("duplicate column".into());
            }
            match *role {
                Column::Name => name = Some(c.text.clone()),
                Column::X(k) if k == chosen => x = number(&c.text),
                Column::Y(k) if k == chosen => y = number(&c.text),
                _ => {}
            }
        }
        let name = name.ok_or("missing name")?;
        if !names.insert(name.clone()) {
            return Err("duplicate name".into());
        }
        points.push(TableRow {
            name,
            x: x.ok_or("missing or invalid X")?,
            y: y.ok_or("missing or invalid Y")?,
            source: format!("стр. {}, строка {}", line.page + 1, line.row),
        });
        i += 1;
    }
    if points.is_empty() {
        return Err("empty table".into());
    }
    Ok(points)
}

const REFERENCE: &str = r#"
from pathlib import Path
import io, sys, tempfile
import pikepdf as p
root, name = Path(sys.argv[1]), sys.argv[2]
sys.path.insert(0, str(root.parent.parent / 'src'))
from drawing_stamps.coordinates import read_coordinates
from drawing_stamps.errors import UnsupportedDocument

with tempfile.TemporaryDirectory() as scratch:
    generated = b''
    if name in ('form', 'damaged-form'):
        with p.open(root / 'coordinates-two-pages.pdf') as pdf:
            page = pdf.pages[1]
            form = p.Stream(pdf, page.obj.Contents.read_bytes(), Type=p.Name.XObject,
                            Subtype=p.Name.Form, BBox=page.mediabox, Resources=page.obj.Resources)
            page.obj.Contents = p.Stream(pdf, b'/F Do')
            page.obj.Resources = p.Dictionary(XObject=p.Dictionary(F=form))
            buffer = io.BytesIO()
            pdf.save(buffer)
            generated = buffer.getvalue()
        if name == 'damaged-form':
            with p.open(io.BytesIO(generated)) as pdf:
                raw = pdf.pages[1].obj.Resources.XObject.F.read_raw_bytes()
            half = len(raw) // 2
            assert generated.count(raw) == 1
            generated = generated.replace(raw, raw[:half] + bytes(len(raw)-half), 1)
        path = Path(scratch) / 'form.pdf'
        path.write_bytes(generated)
    else:
        path = root / ('coordinates-' + name + '.pdf')
    try:
        table = read_coordinates(path)
        rows = ''.join(f'{r.name}\t{r.x}\t{r.y}\t{r.row}\n' for r in table.points)
    except UnsupportedDocument:
        rows = 'REJECT'
    encoded = rows.encode()
    sys.stdout.buffer.write(len(encoded).to_bytes(4, 'big') + encoded + generated)
"#;

#[test]
#[ignore = "requires external synthetic PDFs and the drawing-stamps oracle environment"]
fn differential_tables() {
    let root = PathBuf::from(std::env::var_os("HAYRO_TABLE_PDFS").unwrap());
    let python = std::env::var_os("HAYRO_TEST_PYTHON").unwrap();
    let mut failures = Vec::new();
    for (name, expected_count) in [
        ("one-pair", 12),
        ("two-pairs", 16),
        ("two-pages", 70),
        ("repeated-header", 70),
        ("mangled-x", 0),
        ("missing-x", 0),
        ("numbered-names", 0),
        ("split-columns", 0),
        ("two-tables", 0),
        ("form", 70),
        ("damaged-form", 0),
    ] {
        let oracle = std::process::Command::new(&python)
            .arg("-B")
            .arg("-c")
            .arg(REFERENCE)
            .arg(&root)
            .arg(name)
            .output()
            .unwrap();
        assert!(
            oracle.status.success(),
            "{}",
            String::from_utf8_lossy(&oracle.stderr)
        );
        let n = u32::from_be_bytes(oracle.stdout[..4].try_into().unwrap()) as usize;
        let (reference, generated) = oracle.stdout[4..].split_at(n);
        let expected = std::str::from_utf8(reference).unwrap();
        let reference_count = if expected.trim() == "REJECT" {
            0
        } else {
            expected.lines().count()
        };
        assert_eq!(reference_count, expected_count, "{name}");
        let data = if generated.is_empty() {
            std::fs::read(root.join(format!("coordinates-{name}.pdf"))).unwrap()
        } else {
            generated.to_vec()
        };
        let result = table(data);
        if expected.trim() == "REJECT"
            && let Err(reason) = &result
        {
            if name == "damaged-form" && !reason.contains("PageContent") {
                failures.push("damaged form rejected for unrelated reason".to_string());
            }
            continue;
        }
        let Ok(rows) = result else {
            failures.push(format!("{name}: {}", result.unwrap_err()));
            continue;
        };
        let matches = rows.len() == expected.lines().count()
            && rows.iter().zip(expected.lines()).all(|(row, line)| {
                let fields: Vec<_> = line.split('\t').collect();
                fields.len() == 4
                    && fields[0] == row.name
                    && fields[1].parse().ok() == Some(row.x)
                    && fields[2].parse().ok() == Some(row.y)
                    && fields[3] == row.source
            });
        if !matches {
            failures.push(format!("{name}: different rows ({})", rows.len()));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn text_with_a_missing_font_or_declared_map_is_reported() {
    use hayro_interpret::hayro_syntax::evidence::ReadIssue;
    for (font, expected) in [
        ("", ReadIssue::MissingFont),
        (
            " /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode /Nonexistent >>",
            ReadIssue::MissingCMap,
        ),
        (
            " /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 5 0 R >>",
            ReadIssue::LostText,
        ),
    ] {
        let resources = format!("/Resources << /Font << {font} >> >> /Contents 4 0 R");
        let character_map = b"begincmap 1 begincodespacerange <00> <ff> endcodespacerange 1 beginbfchar <31> <0031> endbfchar endcmap";
        let source = common::one_page(
            100,
            &resources,
            vec![
                common::stream("", b"BT /F 10 Tf (12) Tj ET"),
                common::stream("", character_map),
            ],
        );
        let (pdf, events) = Pdf::with_evidence(source, "").unwrap();
        let mut device = Text::default();
        common::interpret_first_page(&pdf, InterpreterSettings::default(), &mut device);
        assert!(
            events.snapshot().iter().any(|e| e.kind == expected),
            "{:?}",
            events.snapshot()
        );
    }
}
