//! Work across pages whose widgets inherit from the same field chain.
use hayro_annotations::{Appearances, Look, View};
use hayro_interpret::{AnnotationSelection, InterpreterSettings};
use hayro_syntax::{Pdf, work::EXAMINED};

#[path = "../../hayro-syntax/tests/common/allocations.rs"]
mod allocations;
#[path = "../../hayro-interpret/tests/common/fixtures.rs"]
#[allow(dead_code)]
mod fixtures;

fn refs(ids: impl Iterator<Item = usize>) -> String {
    ids.map(|id| format!("{id} 0 R ")).collect()
}

fn form(n: usize) -> Pdf {
    let page = |i| 3 + i;
    let widget = |i| 3 + n + i;
    let field = |i| 3 + 2 * n + i;
    let mut objects = vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{} 0 R] /DA (/Helv 10 Tf 0 g) >> >>",
            field(0)
        )
        .into_bytes(),
        format!("<< /Type /Pages /Count {n} /Kids [{}] >>", refs((0..n).map(page))).into_bytes(),
    ];
    for i in 0..n {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [{} 0 R] >>",
                widget(i)
            )
            .into_bytes(),
        );
    }
    for i in 0..n {
        objects.push(format!("<< /Subtype /Widget /T (f{i}) /V (value {i}) /Rect [10 10 190 50] /Parent {} 0 R >>", field(n - 1)).into_bytes());
    }
    for i in 0..n {
        let parent = if i == 0 {
            "/FT /Tx".to_owned()
        } else {
            format!("/Parent {} 0 R", field(i - 1))
        };
        let kids = if i + 1 == n {
            refs((0..n).map(widget))
        } else {
            format!("{} 0 R", field(i + 1))
        };
        objects.push(format!("<< /T (c{i}) {parent} /Kids [{kids}] >>").into_bytes());
    }
    Pdf::new(fixtures::file(&objects, "")).unwrap()
}

fn work(n: usize) -> (usize, usize) {
    let pdf = form(n);
    let pages = pdf.pages();
    let cache = Appearances::new(pdf.xref(), InterpreterSettings::default().font_resolver);
    EXAMINED.set(0);
    let (_, memory) = allocations::measure(|| {
        for page in pages.iter() {
            let drawn = cache.page(page, AnnotationSelection::View, &View::of(page));
            assert_eq!(drawn.len(), 1);
            assert!(matches!(drawn[0].look(), Look::Generated(a) if !a.glyphs.is_empty()));
        }
    });
    (EXAMINED.get(), memory.allocated)
}

#[test]
fn shared_field_work_grows_linearly_with_pages_and_depth() {
    let [small, large] = [100, 200].map(work);
    assert!(
        large.0 < small.0 * 5 / 2 && large.1 < small.1 * 5 / 2,
        "(lexed, allocated) {small:?} for 100 pages, {large:?} for 200"
    );
}
