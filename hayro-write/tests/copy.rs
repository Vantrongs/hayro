//! What a copy keeps of the source: every resource a form draws with, all of a
//! page's content or an error, one copy of repeated streams, and no encryption.

use hayro_write::hayro_syntax::Pdf;
use hayro_write::hayro_syntax::object::{
    Array, Dict, Name, ObjRef, Object, Rect, Stream, Written, dict_or_stream,
};
use hayro_write::hayro_syntax::page::ContentError;
use hayro_write::pdf_writer::{self, Ref};
use hayro_write::{
    ChunkSettings, ExtractionError, ExtractionQuery, ExtractionResult, FormPlacement, extract,
};

#[path = "../../hayro-syntax/tests/common/fixtures.rs"]
#[allow(dead_code)]
mod fixtures;
#[path = "../../hayro-syntax/tests/common/rc4.rs"]
mod rc4;

fn run(pdf: &Pdf, queries: &[ExtractionQuery]) -> Result<ExtractionResult, ExtractionError> {
    let mut next = Ref::new(1);
    extract(
        pdf,
        Box::new(|| next.bump()),
        ChunkSettings::default(),
        queries,
    )
}

/// The chunk in a file without pages, to read its objects back.
fn reread(result: &ExtractionResult) -> Pdf {
    let (catalog, tree) = (Ref::new(100_000), Ref::new(100_001));
    let mut out = pdf_writer::Pdf::new();
    out.extend(&result.chunk);
    out.catalog(catalog).pages(tree);
    out.pages(tree).count(0);
    Pdf::new(out.finish()).expect("the copy parses")
}

fn get<'a>(pdf: &'a Pdf, r: Ref) -> Stream<'a> {
    pdf.xref()
        .get::<Stream<'_>>(ObjRef::new(r.get().try_into().unwrap(), 0).into())
        .expect("a stream")
}

/// The box and matrix of the appearance of [`shared_stamp`].
const AT: FormPlacement = FormPlacement {
    bbox: [0.0, 0.0, 50.0, 50.0],
    matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
};

/// Two pages that draw the same stamp, whose appearance (object 7) has no
/// resources and draws `/Logo`, which each page's resources give differently.
fn shared_stamp(appearance_entries: &str) -> Pdf {
    let page = |logo: u32| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [6 0 R] \
             /Resources << /XObject << /Logo {logo} 0 R >> >> >>"
        )
        .into_bytes()
    };
    let logo = |color: &str| {
        fixtures::stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 50 50]",
            format!("{color} rg 0 0 50 50 re f").as_bytes(),
        )
    };
    Pdf::new(fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
            page(8),
            page(9),
            b"null".to_vec(),
            b"<< /Type /Annot /Subtype /Stamp /Rect [0 0 50 50] /AP << /N 7 0 R >> >>".to_vec(),
            fixtures::stream(
                &format!("/BBox [0 0 50 50] {appearance_entries}"),
                b"/Logo Do",
            ),
            logo("1 0 0"),
            logo("0 1 0"),
        ],
        "",
    ))
    .unwrap()
}

#[test]
fn completed_chunks_arrive_before_later_references_are_allocated() {
    use hayro_write::{ExtractToError, extract_to};
    use std::{cell::Cell, io};

    let source = shared_stamp("");
    let queries = [0, 1].map(ExtractionQuery::new_page);
    let expected = run(&source, &queries).unwrap();
    let next = Cell::new(1);
    let allocate = || {
        let n = next.get();
        next.set(n + 1);
        Ref::new(n)
    };
    let mut submissions = Vec::new();
    let mut combined = pdf_writer::Chunk::new();
    let result = extract_to(
        &source,
        Box::new(allocate),
        ChunkSettings::default(),
        &queries,
        &mut |chunk| {
            submissions.push(next.get());
            combined.extend(&chunk);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(combined.as_bytes(), expected.chunk.as_bytes());
    assert_eq!(result.root_refs[1].unwrap(), expected.root_refs[1].unwrap());
    assert!(submissions[0] < *submissions.last().unwrap());

    for (stop, &allocated) in submissions.iter().enumerate() {
        next.set(1);
        let mut calls = 0;
        let error = extract_to(
            &source,
            Box::new(allocate),
            ChunkSettings::default(),
            &queries,
            &mut |_| {
                calls += 1;
                if calls == stop + 1 {
                    Err(io::Error::other("sink full"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error, ExtractToError::Sink(e) if e.to_string() == "sink full"));
        assert_eq!(calls, stop + 1);
        assert_eq!(next.get(), allocated);
    }
}

#[test]
fn sink_reads_are_outside_extraction_loss_accounting() {
    let source = graph(14, |_| b"<< /Broken >".to_vec());
    let broken = ObjRef::new(14, 0).into();
    let mut next = Ref::new(1);
    let (result, lost) = source.xref().watch(|| {
        hayro_write::extract_to(
            &source,
            Box::new(|| next.bump()),
            ChunkSettings::default(),
            &[ExtractionQuery::new_page(0)],
            &mut |_| {
                assert!(source.xref().get::<Object<'_>>(broken).is_none());
                Ok(())
            },
        )
    });
    assert!(result.unwrap().root_refs[0].is_ok());
    assert_eq!(lost, Some(broken));
}

#[test]
fn a_form_without_resources_takes_its_page_s() {
    let source = shared_stamp("");
    let appearance = ObjRef::new(7, 0);
    let queries = [0, 1, 0].map(|page| ExtractionQuery::new_form(appearance, page, AT));
    let result = run(&source, &queries).unwrap();
    let roots: Vec<Ref> = result.root_refs.iter().map(|r| r.unwrap()).collect();
    assert_ne!(roots[0], roots[1], "one copy for each page's resources");
    assert_eq!(roots[0], roots[2], "one copy for each page");
    let copy = reread(&result);
    let colors: Vec<Vec<u8>> = roots[..2]
        .iter()
        .map(|&root| {
            let logo = get(&copy, root)
                .dict()
                .get::<Dict<'_>>(b"Resources")
                .and_then(|r| r.get::<Dict<'_>>(b"XObject"))
                .and_then(|x| x.get::<Stream<'_>>(b"Logo"))
                .expect("the page's /Logo comes with the appearance");
            logo.decoded().unwrap().to_vec()
        })
        .collect();
    assert_eq!(colors[0], b"1 0 0 rg 0 0 50 50 re f");
    assert_eq!(colors[1], b"0 1 0 rg 0 0 50 50 re f");
}

#[test]
fn a_form_with_its_own_resources_is_copied_once() {
    let source = shared_stamp("/Resources << /XObject << /Logo 8 0 R >> >>");
    let appearance = ObjRef::new(7, 0);
    let queries = [0, 1].map(|page| ExtractionQuery::new_form(appearance, page, AT));
    let result = run(&source, &queries).unwrap();
    let roots: Vec<Ref> = result.root_refs.iter().map(|r| r.unwrap()).collect();
    assert_eq!(roots[0], roots[1]);
}

/// One page drawing two images whose dictionaries refer to nothing, and a third
/// that refers to a color space.
fn repeated_streams(second: &[u8]) -> Pdf {
    let image = |data: &[u8], color_space: &str| {
        fixtures::stream(
            &format!(
                "/Type /XObject /Subtype /Image /Width 2 /Height 1 /BitsPerComponent 8 /ColorSpace {color_space}"
            ),
            data,
        )
    };
    Pdf::new(fixtures::one_page(
        200,
        "/Resources << /XObject << /A 4 0 R /B 5 0 R /C 6 0 R /D 7 0 R >> >> /Contents 9 0 R",
        vec![
            image(b"\x00\xff", "/DeviceGray"),
            image(second, "/DeviceGray"),
            image(b"\x00\xff", "8 0 R"),
            image(b"\x00\xff", "8 0 R"),
            b"/DeviceGray".to_vec(),
            fixtures::stream("", b"/A Do /B Do /C Do /D Do"),
        ],
    ))
    .unwrap()
}

/// The copies the entries of the page's `/XObject` dictionary refer to.
fn image_refs(source: &Pdf) -> Vec<Ref> {
    let result = run(source, &[ExtractionQuery::new_page(0)]).unwrap();
    let text = String::from_utf8_lossy(result.chunk.as_bytes()).into_owned();
    ["A", "B", "C", "D"]
        .iter()
        .map(|name| {
            let at = text.find(&format!("/{name} ")).unwrap() + name.len() + 2;
            let number = text[at..].split(' ').next().unwrap();
            Ref::new(number.parse().unwrap())
        })
        .collect()
}

#[test]
fn equal_streams_that_refer_to_nothing_are_copied_once() {
    let refs = image_refs(&repeated_streams(b"\x00\xff"));
    assert_eq!(refs[0], refs[1]);
    // Streams that refer to other objects are copied each.
    assert_ne!(refs[2], refs[3]);
    assert_ne!(refs[0], refs[2]);
    let refs = image_refs(&repeated_streams(b"\xff\x00"));
    assert_ne!(refs[0], refs[1]);
}

#[test]
fn a_user_space_form_has_the_callers_box_and_no_matrix() {
    let source = Pdf::new(fixtures::one_page(
        200,
        "/CropBox [100 100 100 100] /Rotate 90 /Contents 4 0 R",
        vec![fixtures::stream("", b"0 0 200 200 re f")],
    ))
    .unwrap();
    let query = ExtractionQuery::new_user_space_xobject(0, [-10.0, 0.0, 200.0, 210.0]);
    let result = run(&source, &[query]).unwrap();
    let copy = reread(&result);
    let form = get(&copy, result.root_refs[0].unwrap());
    let bbox = form.dict().get::<Rect>(b"BBox").unwrap();
    assert_eq!(
        [bbox.x0, bbox.y0, bbox.x1, bbox.y1],
        [-10.0, 0.0, 200.0, 210.0]
    );
    assert!(form.dict().get::<[f32; 6]>(b"Matrix").is_none());
    assert_eq!(form.decoded().unwrap().as_ref(), b"0 0 200 200 re f");
}

/// A page content under a predictor whose last row is cut short is copied with that
/// row, as a page and as forms, as `MuPDF` draws it.
#[test]
fn a_content_row_cut_short_is_copied() {
    let source = Pdf::new(fixtures::one_page(
        100,
        "/Contents 4 0 R",
        vec![fixtures::cut_row_content_stream()],
    ))
    .unwrap();
    let result = run(&source, &page_queries(0, [100.0, 100.0])).unwrap();
    let copy = reread(&result);
    for root in &result.root_refs {
        let root = root.unwrap();
        let content = match copy
            .xref()
            .get::<Stream<'_>>(ObjRef::new(root.get().try_into().unwrap(), 0).into())
        {
            Some(form) => form,
            None => copied_dict(&copy, root)
                .get::<Stream<'_>>(b"Contents")
                .unwrap(),
        };
        assert_eq!(
            content.decoded().unwrap().as_ref(),
            fixtures::CUT_ROW_CONTENT
        );
    }
}

#[test]
fn crypt_filters_are_left_out_of_the_copy() {
    // An unencrypted file, where a reader passes /Crypt data through.
    let data = fixtures::stored_zlib(b"0 0 10 10 re f", 64);
    let source = Pdf::new(fixtures::one_page(
        200,
        "/Resources << /XObject << /A 4 0 R /B 5 0 R >> >>",
        vec![
            fixtures::stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Filter /Crypt \
                 /DecodeParms << /Name /Identity >>",
                b"0 0 10 10 re f",
            ),
            fixtures::stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Filter [/Crypt /FlateDecode] \
                 /DecodeParms [<< /Name /Identity >> null]",
                &data,
            ),
        ],
    ))
    .unwrap();
    let result = run(&source, &[ExtractionQuery::new_page(0)]).unwrap();
    let copy = reread(&result);
    let text = String::from_utf8_lossy(result.chunk.as_bytes()).into_owned();
    assert!(!text.contains("Crypt"), "{text}");
    assert!(!text.contains("Identity"), "{text}");
    let mut decoded = Vec::new();
    for number in 1..20 {
        if let Some(stream) = copy.xref().get::<Stream<'_>>(ObjRef::new(number, 0).into())
            && stream.dict().get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Form".as_slice())
        {
            decoded.push(stream.decoded().unwrap().to_vec());
        }
    }
    assert_eq!(
        decoded,
        [b"0 0 10 10 re f".to_vec(), b"0 0 10 10 re f".to_vec()]
    );
}

/// Each retained filter keeps the parameters at its position in the source array.
#[test]
fn crypt_filters_are_left_out_with_the_parameters_in_their_places() {
    const CONTENT: &[u8] = b"0 0 10 10 re f";
    // Two rows of 7 bytes under PNG filter 0.
    let rows = [b"\0".as_slice(), &CONTENT[..7], b"\0", &CONTENT[7..]].concat();
    let data = fixtures::stored_zlib(&rows, 64);
    let predictor = "<< /Predictor 12 /Columns 7 >>";
    let forms = [
        (
            format!("/Filter [null /Crypt /FlateDecode] /DP [null null {predictor}]"),
            rows.as_slice(),
        ),
        (
            format!("/Filter [null /Crypt /FlateDecode] /DecodeParms [null null {predictor}]"),
            CONTENT,
        ),
        (
            format!(
                "/Filter [/Crypt null /FlateDecode] /DP [<< /Name /Identity >> null {predictor}] \
             /DecodeParms [<< /Predictor 1 >>]"
            ),
            rows.as_slice(),
        ),
        (
            "/Filter [/Crypt /FlateDecode] /DecodeParms 9 0 R /DP 9 0 R".to_string(),
            CONTENT,
        ),
        (
            "/Filter [/Crypt 1 /FlateDecode] /DecodeParms [null 10 0 R 10 0 R]".to_string(),
            CONTENT,
        ),
    ];
    let mut objects: Vec<Vec<u8>> = forms
        .iter()
        .map(|(entries, _)| {
            fixtures::stream(
                &format!("/Type /XObject /Subtype /Form /BBox [0 0 9 9] {entries}"),
                &data,
            )
        })
        .collect();
    objects.push(format!("[null {predictor}]").into_bytes());
    objects.push(predictor.as_bytes().to_vec());
    let names: String = (0..forms.len())
        .map(|i| format!("/X{i} {} 0 R ", i + 4))
        .collect();
    let source = Pdf::new(fixtures::one_page(
        200,
        &format!("/Resources << /XObject << {names}>> >>"),
        objects,
    ))
    .unwrap();
    for (number, (entries, expected)) in (4..).zip(&forms) {
        let stream: Stream<'_> = source.xref().get(ObjRef::new(number, 0).into()).unwrap();
        assert_eq!(stream.decoded().unwrap().as_ref(), *expected, "{entries}");
    }
    let result = run(&source, &[ExtractionQuery::new_page(0)]).unwrap();
    let copy = reread(&result);
    let text = String::from_utf8_lossy(result.chunk.as_bytes()).into_owned();
    assert!(!text.contains("Crypt"), "{text}");
    let x_objects = copied_dict(&copy, result.root_refs[0].unwrap())
        .get::<Dict<'_>>(b"Resources")
        .and_then(|r| r.get::<Dict<'_>>(b"XObject"))
        .expect("the copy draws the forms");
    for (i, (entries, expected)) in forms.iter().enumerate() {
        let form = x_objects
            .get::<Stream<'_>>(format!("X{i}").as_bytes())
            .expect("a copied form");
        assert_eq!(form.decoded().unwrap().as_ref(), *expected, "{entries}");
        let dp = form.dict().get::<Array<'_>>(b"DP");
        assert_eq!(dp.is_some(), entries.contains("/DP"), "{entries}");
        if let Some(dp) = dp {
            let mut params = dp.written().collect::<Vec<_>>();
            assert_eq!(params.len(), form.filter_entries().entries().len());
            assert!(
                matches!(params.pop(), Some(Written::Dict(d)) if d.get::<i32>(b"Predictor") == Some(12))
            );
            assert!(params.iter().all(|p| matches!(p, Written::Null)));
        }
    }
}

#[test]
fn a_page_whose_content_cannot_be_read_is_an_error() {
    let source = Pdf::new(fixtures::one_page(
        200,
        "/Contents [4 0 R 5 0 R]",
        vec![
            fixtures::stream("", b"0 0 10 10 re f"),
            fixtures::stream(
                "/Filter /FlateDecode",
                b"not flate at all, not flate at all",
            ),
        ],
    ))
    .unwrap();
    for query in [
        ExtractionQuery::new_xobject(0),
        ExtractionQuery::new_user_space_xobject(0, [0.0, 0.0, 200.0, 200.0]),
        ExtractionQuery::new_page(0),
    ] {
        let result = run(&source, &[query]).unwrap();
        assert!(
            matches!(
                result.root_refs[0],
                Err(ExtractionError::Content(0, ContentError::Decode(Some(id), _)))
                    if id.obj_number == 5
            ),
            "{:?}",
            result.root_refs[0]
        );
    }
}

/// A file of `n` pages that inherit resources with `n` fonts, each in its own form.
fn copied_with_shared_fonts(n: usize) -> (Pdf, ExtractionResult) {
    let names: Vec<String> = (0..n).map(|i| format!("/F{i} {i}")).collect();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", i + 3)).collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!(
            "<< /Type /Pages /Count {n} /Kids [{}] /Resources << /Font << {} >> >> >>",
            kids.join(" "),
            names.join(" ")
        )
        .into_bytes(),
    ];
    let page = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec();
    objects.extend(std::iter::repeat_n(page, n));
    let source = Pdf::new(fixtures::file(&objects, "")).unwrap();
    let queries: Vec<_> = (0..n)
        .map(|page| ExtractionQuery::new_user_space_xobject(page, [0.0, 0.0, 200.0, 200.0]))
        .collect();
    let result = run(&source, &queries).unwrap();
    (reread(&result), result)
}

// Forms of pages that share their resources share one copy of them: copying `n`
// pages that share `n` fonts writes a file linear in `n`, and each form has them all.
#[test]
fn resources_pages_share_are_copied_once() {
    let [small, large] = [256, 512].map(|n| {
        let (copy, result) = copied_with_shared_fonts(n);
        for root in &result.root_refs {
            let fonts = get(&copy, root.unwrap())
                .dict()
                .get::<Dict<'_>>(b"Resources")
                .and_then(|resources| resources.get::<Dict<'_>>(b"Font"))
                .unwrap();
            assert_eq!(fonts.len(), n);
        }
        result.chunk.len()
    });
    assert!(
        large < small * 21 / 10,
        "{small} bytes for 256 pages, {large} for 512"
    );
}

/// A file of `n` pages that share one `/Font` category of `n` fonts, each page with
/// its own `/XObject` category, and the copy of each page as a form.
fn copied_with_own_xobjects(n: usize) -> (Pdf, ExtractionResult) {
    let fonts: Vec<String> = (0..n).map(|i| format!("/F{i} 4 0 R")).collect();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 5 + 2 * i)).collect();
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Count {n} /Kids [{}] >>", kids.join(" ")).into_bytes(),
        format!("<< {} >>", fonts.join(" ")).into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for i in 0..n {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] \
                 /Resources << /Font 3 0 R /XObject << /X{i} {} 0 R >> >> >>",
                6 + 2 * i
            )
            .into_bytes(),
        );
        objects.push(fixtures::stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 50 50]",
            b"0 0 50 50 re f",
        ));
    }
    let source = Pdf::new(fixtures::file(&objects, "")).unwrap();
    let queries: Vec<_> = (0..n)
        .map(|page| ExtractionQuery::new_user_space_xobject(page, [0.0, 0.0, 200.0, 200.0]))
        .collect();
    let result = run(&source, &queries).unwrap();
    (reread(&result), result)
}

// A resource category pages share is copied once, whatever the pages' other
// categories: copying `n` pages that share `n` fonts, each with its own form, writes a
// file linear in `n`, and each page has all the fonts and its own form.
#[test]
fn a_category_pages_share_is_copied_once() {
    let [small, large] = [256, 512].map(|n| {
        let (copy, result) = copied_with_own_xobjects(n);
        for (i, root) in result.root_refs.iter().enumerate() {
            let form = get(&copy, root.unwrap());
            let resources = form.dict().get::<Dict<'_>>(b"Resources").unwrap();
            assert_eq!(resources.get::<Dict<'_>>(b"Font").unwrap().len(), n);
            let x_objects = resources.get::<Dict<'_>>(b"XObject").unwrap();
            assert_eq!(x_objects.len(), 1);
            let own = x_objects.get::<Stream<'_>>(format!("X{i}").as_bytes());
            assert_eq!(own.unwrap().decoded().unwrap().as_ref(), b"0 0 50 50 re f");
        }
        result.chunk.len()
    });
    assert!(
        large < small * 21 / 10,
        "{small} bytes for 256 pages, {large} for 512"
    );
}

/// The dictionary of the copy's object `root`, a page's or a form's.
fn copied_dict(copy: &Pdf, root: Ref) -> Dict<'_> {
    let object = copy
        .xref()
        .get::<Object<'_>>(ObjRef::new(root.get().try_into().unwrap(), 0).into())
        .expect("a copy");
    dict_or_stream(&object).expect("a page or a form").0.clone()
}

/// The queries copying page `page` whole, as a page and as forms.
fn page_queries(page: usize, size: [f32; 2]) -> [ExtractionQuery; 3] {
    [
        ExtractionQuery::new_page(page),
        ExtractionQuery::new_xobject(page),
        ExtractionQuery::new_user_space_xobject(page, [0.0, 0.0, size[0].into(), size[1].into()]),
    ]
}

// Pages drawn with entries of an encrypted file's table that lead to one object are
// copied with that object's colors, as it was encrypted, copied alone or together.
#[test]
fn pages_drawn_with_entries_leading_to_one_object_are_copied_with_its_colors() {
    for whole in [true, false] {
        let source = Pdf::new(rc4::aliased(whole)).unwrap();
        assert!(source.pages().iter().all(|p| p.stored_contents().is_none()));
        for pages in [&[0][..], &[1], &[0, 1], &[1, 0]] {
            for kind in 0..3 {
                let queries: Vec<_> = pages
                    .iter()
                    .map(|&page| page_queries(page, [100.0, 100.0])[kind])
                    .collect();
                let result = run(&source, &queries).unwrap();
                let copy = reread(&result);
                for (&page, root) in pages.iter().zip(&result.root_refs) {
                    let space = copied_dict(&copy, root.unwrap())
                        .get::<Dict<'_>>(b"Resources")
                        .and_then(|r| r.get::<Dict<'_>>(b"ColorSpace"))
                        .and_then(|c| c.get::<Array<'_>>(b"CS"))
                        .expect("the copy is drawn with /CS");
                    let palette = match space.iter::<Object<'_>>().nth(3) {
                        Some(Object::String(palette)) => palette.to_vec(),
                        other => panic!("no palette: {other:?}"),
                    };
                    assert_eq!(
                        palette,
                        rc4::PALETTE,
                        "whole: {whole}, pages {pages:?}, query {kind}, page {page}"
                    );
                }
            }
        }
    }
}

/// A file of one 200 × 200 pt page under a node with `node` entries, the page with
/// `page` entries besides its type, parent, box and content, and object 5 `fifth`, a
/// font as object 6, and as object 7 an appearance stream with `appearance` entries.
fn drawn_with(node: &str, page: &str, fifth: &str, appearance: &str) -> Pdf {
    Pdf::new(fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [3 0 R] /Count 1 {node} >>").into_bytes(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R {page} >>"
            )
            .into_bytes(),
            fixtures::stream("", b"BT /F1 12 Tf 10 10 Td (HELLO) Tj ET"),
            fifth.as_bytes().to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            fixtures::stream(&format!("/BBox [0 0 50 50] {appearance}"), b"0 0 5 5 re f"),
        ],
        "",
    ))
    .unwrap()
}

// A page drawn with an object the file lists but that cannot be read, its resources,
// a category of them, resources or a box it inherits, fails the extraction rather
// than giving a copy without what it lost; one the page tree cannot read, as its own
// dictionary, may have held pages, and fails it too. So does an appearance whose own
// resources cannot be read. An object the file does not hold, or one the page is not
// drawn with, as /Thumb, loses nothing.
#[test]
fn a_page_drawn_with_an_object_that_cannot_be_read_is_an_error() {
    let fonts = "<< /Font << /F1 6 0 R >> /Broken >";
    let lost = |number| ObjRef::new(number, 0);
    for (node, page, fifth, object) in [
        ("", "/Resources 5 0 R", fonts, 5),
        (
            "",
            "/Resources << /Font 5 0 R >>",
            "<< /F1 6 0 R /Broken >",
            5,
        ),
        ("/Resources 5 0 R", "", fonts, 5),
        ("/CropBox 5 0 R", "", "[0 0 200 200", 5),
    ] {
        let source = drawn_with(node, page, fifth, "");
        for query in page_queries(0, [200.0, 200.0]) {
            let result = run(&source, &[query]);
            assert!(
                matches!(result, Err(ExtractionError::UnreadablePage(0, id)) if id == lost(object)),
                "{node} {page} {fifth}: {:?}",
                result.map(|r| r.root_refs)
            );
        }
        // An appearance drawn with the page's resources, as it has none.
        let result = run(&source, &[ExtractionQuery::new_form(lost(7), 0, AT)]);
        assert!(
            matches!(result, Err(ExtractionError::UnreadablePage(0, id)) if id == lost(object)),
            "{node} {page} {fifth}: {:?}",
            result.map(|r| r.root_refs)
        );
    }
    let source = drawn_with("", "/Broken >", "null", "");
    for query in page_queries(0, [200.0, 200.0]) {
        let result = run(&source, &[query]);
        assert!(
            matches!(result, Err(ExtractionError::UnreadablePageTree(id)) if id == lost(3)),
            "{:?}",
            result.map(|r| r.root_refs)
        );
    }
    let source = drawn_with(
        "",
        "/Resources << /Font << /F1 6 0 R >> >>",
        fonts,
        "/Resources 5 0 R",
    );
    let result = run(&source, &[ExtractionQuery::new_form(lost(7), 0, AT)]);
    assert!(
        matches!(result, Err(ExtractionError::UnreadablePage(0, id)) if id == lost(5)),
        "{:?}",
        result.map(|r| r.root_refs)
    );
    for (node, page) in [
        ("", "/Resources 9 0 R"),
        ("/Resources 9 0 R", ""),
        ("", "/Resources << /Font << /F1 6 0 R >> >> /Thumb 5 0 R"),
    ] {
        let source = drawn_with(node, page, "<< /Broken >", "");
        for query in page_queries(0, [200.0, 200.0]) {
            let result = run(&source, &[query]).unwrap();
            assert!(
                result.root_refs[0].is_ok(),
                "{node} {page}: {:?}",
                result.root_refs[0]
            );
        }
    }
}

// A page whose dictionary holds a name with a `#` that is no escape, a name as
// `MuPDF` reads it (`PyMuPDF` 1.28.2), is read and copied whole, its box and its
// drawing: the file's table, which is sound, is checked by reading each object as
// reading it does.
#[test]
fn a_page_holding_a_name_that_is_no_key_is_copied_whole() {
    const DRAWING: &[u8] = b"0 0 1 rg 0 0 50 50 re f";
    let source = Pdf::new(fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 700] /Contents 4 0 R /Broken#zz 5 >>"
                .to_vec(),
            fixtures::stream("", DRAWING),
        ],
        "",
    ))
    .unwrap();
    let media_box = source.pages()[0].media_box();
    assert_eq!(
        [media_box.x0, media_box.y0, media_box.x1, media_box.y1],
        [0.0, 0.0, 600.0, 700.0]
    );
    for (kind, query) in page_queries(0, [600.0, 700.0]).into_iter().enumerate() {
        let result = run(&source, &[query]).unwrap();
        let copy = reread(&result);
        let root = result.root_refs[0].unwrap();
        let (bounds, drawing) = if kind == 0 {
            let page = copied_dict(&copy, root);
            let contents = page.get::<Stream<'_>>(b"Contents").expect("contents");
            (
                page.get::<Rect>(b"MediaBox"),
                contents.decoded().unwrap().to_vec(),
            )
        } else {
            let form = get(&copy, root);
            (
                form.dict().get::<Rect>(b"BBox"),
                form.decoded().unwrap().to_vec(),
            )
        };
        let bounds = bounds.expect("a box");
        assert_eq!(
            [bounds.x0, bounds.y0, bounds.x1, bounds.y1],
            [0.0, 0.0, 600.0, 700.0],
            "query {kind}"
        );
        assert_eq!(drawing, DRAWING, "query {kind}");
    }
}

/// Whether copying page `page` of `source` with each kind of query gives a whole
/// copy (`true`) or an error (`false`); the one error the queries meet is returned.
fn copied_whole(source: &Pdf, page: usize) -> Result<(), ExtractionError> {
    for query in page_queries(page, [200.0, 200.0]) {
        let result = run(source, &[query])?;
        if let Some(Err(error)) = result.root_refs.into_iter().next() {
            return Err(error);
        }
    }
    Ok(())
}

/// The objects of a file of one page drawn with each kind of object a copy reads: a
/// node it inherits a box from, a box holding a referred number, a rotation, two
/// content streams, resources, a category of fonts, a font, an image with a color
/// space; and with objects no copy is drawn with: an image's and the catalog's
/// metadata, a thumbnail and private data. Object `n` is at index `n - 1`.
const GRAPH: [&str; 17] = [
    "<< /Type /Catalog /Pages 2 0 R /Metadata 17 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox 8 0 R >>",
    "<< /Type /Page /Parent 2 0 R /Contents [4 0 R 5 0 R] /Resources 6 0 R \
     /CropBox [0 0 9 0 R 200] /Rotate 10 0 R /Thumb 15 0 R /PieceInfo 16 0 R >>",
    "STREAM BT /F1 12 Tf 10 10 Td (HI) Tj ET",
    "STREAM q 20 0 0 20 50 50 cm /Im Do Q",
    "<< /Font 7 0 R /XObject << /Im 11 0 R >> >>",
    "<< /F1 12 0 R >>",
    "[0 0 200 200]",
    "200",
    "0",
    "STREAM /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace 13 0 R \
     /BitsPerComponent 8 /Metadata 14 0 R|x",
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    "/DeviceGray",
    "STREAM /Type /Metadata /Subtype /XML|<x/>",
    "STREAM /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8|x",
    "<< /App << /Private 1 >> >>",
    "STREAM /Type /Metadata /Subtype /XML|<x/>",
];

/// The objects of [`GRAPH`] that no copy of its page is drawn with.
const NOT_DRAWN_WITH: [u32; 4] = [14, 15, 16, 17];

/// [`GRAPH`] with object `broken` replaced by what `broken_as` makes of it.
fn graph(broken: u32, broken_as: impl Fn(&str) -> Vec<u8>) -> Pdf {
    let objects: Vec<Vec<u8>> = GRAPH
        .iter()
        .zip(1..)
        .map(|(object, number)| {
            if number == broken {
                return broken_as(object);
            }
            match object.strip_prefix("STREAM ") {
                Some(stream) => match stream.split_once('|') {
                    Some((dict, data)) => fixtures::stream(dict, data.as_bytes()),
                    None => fixtures::stream("", stream.as_bytes()),
                },
                None => object.as_bytes().to_vec(),
            }
        })
        .collect();
    Pdf::new(fixtures::file(&objects, "")).unwrap()
}

// One object a page's copy is drawn with that the file lists but that cannot be read,
// wherever it is in what the copy reads, fails the copy; one it is not drawn with,
// metadata, a thumbnail, private data, does not. So does a stream whose dictionary
// can be read but whose data cannot.
#[test]
fn an_object_that_cannot_be_read_fails_a_copy_exactly_where_it_is_drawn_with() {
    let whole = graph(0, |_| unreachable!());
    copied_whole(&whole, 0).expect("the whole file is copied");
    for broken in 2..=GRAPH.len() as u32 {
        let drawn_with = !NOT_DRAWN_WITH.contains(&broken);
        let source = graph(broken, |_| b"<< /Broken >".to_vec());
        let copied = copied_whole(&source, 0);
        assert_eq!(copied.is_ok(), !drawn_with, "object {broken}: {copied:?}");
        if GRAPH[broken as usize - 1].starts_with("STREAM ") {
            // Data in another file, which a reader cannot read.
            let source = graph(broken, |_| fixtures::stream("/F (elsewhere)", b"x"));
            let copied = copied_whole(&source, 0);
            assert_eq!(
                copied.is_ok(),
                !drawn_with,
                "data of object {broken}: {copied:?}"
            );
        }
    }
}

// What reading one page lost, read once for the pages that share it, is lost to each
// of them however often it is read: a box they share whose number cannot be read, a
// category of resources whose font cannot be, content whose stream cannot be.
#[test]
fn a_page_sharing_what_another_read_without_an_object_is_not_copied() {
    for (shared, fifth) in [
        ("/MediaBox 5 0 R", "[0 0 6 0 R 200]"),
        ("/MediaBox [0 0 6 0 R 200]", "null"),
        ("/Resources << /Font 5 0 R >>", "<< /F1 6 0 R >>"),
        ("/Contents [5 0 R 6 0 R]", "null"),
    ] {
        let source = Pdf::new(fixtures::file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>".to_vec(),
                format!("<< /Type /Page /Parent 2 0 R {shared} >>").into_bytes(),
                format!("<< /Type /Page /Parent 2 0 R {shared} >>").into_bytes(),
                fifth.as_bytes().to_vec(),
                b"<< /Broken >".to_vec(),
            ],
            "",
        ))
        .unwrap();
        for order in [[0, 1], [1, 0]] {
            for page in order {
                for _ in 0..2 {
                    let copied = copied_whole(&source, page);
                    assert!(copied.is_err(), "{shared}, page {page} of {order:?}");
                }
            }
        }
    }
}

// A page tree whose /Kids cannot be read may have held pages: copying any page fails,
// rather than a copy of the file without them. /Kids the file does not hold lose
// nothing.
#[test]
fn a_page_tree_whose_kids_cannot_be_read_fails_every_copy() {
    for (kids, whole) in [("[6 0 R", false), ("[6 0 R]", true), ("null", true)] {
        let source = Pdf::new(fixtures::file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R 4 0 R] /MediaBox [0 0 200 200] >>".to_vec(),
                b"<< /Type /Pages /Parent 2 0 R /Kids 5 0 R >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R >>".to_vec(),
                kids.as_bytes().to_vec(),
                b"<< /Type /Page /Parent 3 0 R >>".to_vec(),
            ],
            "",
        ))
        .unwrap();
        let pages = source.pages().len();
        let copied = copied_whole(&source, 0);
        if whole {
            assert_eq!(pages, if kids == "null" { 1 } else { 2 }, "{kids}");
            copied.expect(kids);
        } else {
            assert!(
                matches!(copied, Err(ExtractionError::UnreadablePageTree(id)) if id == ObjRef::new(5, 0)),
                "{kids}: {copied:?}"
            );
        }
    }
}

// A category of resources whose dictionary can be read, written as a stream whose data
// cannot be, is the dictionary: its font is copied, and the page is drawn with it.
#[test]
fn a_category_whose_stream_data_cannot_be_read_is_copied_as_its_dictionary() {
    // Last, so that no stream's end after it is taken for its own.
    let source = Pdf::new(fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
              /Resources << /Font 6 0 R >> >>"
                .to_vec(),
            fixtures::stream("", b"BT /F1 12 Tf 10 10 Td (HELLO) Tj ET"),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            b"<< /F1 5 0 R /Length 9999 >>\nstream\nshort of its length".to_vec(),
        ],
        "",
    ))
    .unwrap();
    for query in page_queries(0, [200.0, 200.0]) {
        let result = run(&source, &[query]).unwrap();
        let copy = reread(&result);
        let font = copied_dict(&copy, result.root_refs[0].unwrap())
            .get::<Dict<'_>>(b"Resources")
            .and_then(|r| r.get::<Dict<'_>>(b"Font"))
            .and_then(|f| f.get::<Dict<'_>>(b"F1"))
            .expect("the font is copied");
        assert_eq!(
            font.get::<Name<'_>>(b"BaseFont").as_deref(),
            Some(b"Helvetica".as_slice())
        );
    }
}

/// `value`, read from `pdf`, shown with each reference as what it leads to, `null`
/// where it leads to nothing: what a reader makes of it.
fn shown(pdf: &Pdf, value: &Written<'_>) -> String {
    match value {
        Written::Ref(r) => match pdf.xref().written((*r).into()) {
            None | Some(Written::Null) => "R(null)".into(),
            Some(target) => format!("R({})", shown(pdf, &target)),
        },
        Written::Null => "null".into(),
        Written::Boolean(b) => format!("{b}"),
        Written::Number(token) => format!("N({})", String::from_utf8_lossy(token)),
        Written::String(s) => format!("S{:?}", s.as_bytes()),
        Written::Name(n) => format!("/{:?}", n.as_ref()),
        Written::Dict(d) => {
            let entries: Vec<String> = d
                .written()
                .map(|(k, v)| format!("{:?}:{}", k.as_ref(), shown(pdf, &v)))
                .collect();
            format!("<<{}>>", entries.join(","))
        }
        Written::Array(a) => {
            let items: Vec<String> = a.written().map(|v| shown(pdf, &v)).collect();
            format!("[{}]", items.join(","))
        }
        Written::Stream(_) => "stream".into(),
    }
}

/// The values of a resource form's dictionary, as `PyMuPDF` 1.28.2 reads them in
/// the source (`Document::xref_get_key`): numbers whose tokens it reads otherwise
/// than their values say (`4294967297` as 1, `--5` as -5, `5.0` as a real,
/// `4294967297.5` as 1.5), names whose `#` is no escape, strings with octal
/// escapes beyond a byte and line ends, and references to no object, direct, in
/// arrays and dictionaries, and as a key's value, which `MuPDF` tells from `null`.
const WRITTEN: &[&str] = &[
    "4294967297",
    "--5",
    "5.0",
    "612.0",
    ".5",
    "3-",
    "1.-5",
    "-0.0",
    "0000000001.5",
    "4294967297.5",
    "99999999999999999999",
    "2147483648",
    "/A#2",
    "/A#G1",
    "/A##41",
    "/A#20B",
    "/A#00",
    "(\\777)",
    "(a\r\nb)",
    "(a\\\n\nb)",
    "<414>",
    "true",
    "foo",
    "[1 2.5 /N (s) [null true] << /K 99 0 R >> 99 0 R]",
    "<< /A 99 0 R /B 5 0 R >>",
    "99 0 R",
    "5 0 R",
];

/// Every value a copy writes is read as the source's is: a number as the bytes it
/// is written as, a name or string as the bytes it is read as, a reference to no
/// object as a reference to an object that is `null`, never a direct `null`.
#[test]
fn values_are_copied_as_the_file_writes_them() {
    let entries: String = WRITTEN
        .iter()
        .enumerate()
        .map(|(i, v)| format!("/K{i} {v} "))
        .collect();
    let source = Pdf::new(fixtures::one_page(
        200,
        "/Resources << /XObject << /X 4 0 R >> >> /Contents 6 0 R",
        vec![
            fixtures::stream(
                &format!("/Type /XObject /Subtype /Form /BBox [0 0 9 9] {entries}"),
                b"",
            ),
            b"4294967297".to_vec(),
            fixtures::stream("", b"/X Do"),
        ],
    ))
    .unwrap();
    let form = source
        .xref()
        .get::<Stream<'_>>(ObjRef::new(4, 0).into())
        .unwrap();
    for query in page_queries(0, [200.0, 200.0]) {
        let result = run(&source, &[query]).unwrap();
        let copy = reread(&result);
        let copied = (1..100)
            .filter_map(|n| copy.xref().get::<Stream<'_>>(ObjRef::new(n, 0).into()))
            .find(|s| s.dict().contains_key(b"K0"))
            .expect("the form's copy");
        for (i, value) in WRITTEN.iter().enumerate() {
            let key = format!("K{i}");
            let read = |pdf: &Pdf, stream: &Stream<'_>| {
                shown(pdf, &stream.dict().get_written(key.as_bytes()).unwrap())
            };
            assert_eq!(read(&copy, &copied), read(&source, &form), "{value:?}");
        }
        let text = String::from_utf8_lossy(result.chunk.as_bytes()).into_owned();
        for token in ["/K0 4294967297", "/K1 --5", "/K2 5.0", "/K9 4294967297.5"] {
            assert!(text.contains(token), "{token} in {text}");
        }
        assert!(
            !text.contains("null>>"),
            "a reference written as null: {text}"
        );
    }
}

/// A string of an encrypted file is copied as it decrypts.
#[test]
fn strings_of_an_encrypted_file_are_copied_decrypted() {
    let source = Pdf::new(rc4::file(
        &[
            rc4::Part::Object("<< /Type /Catalog /Pages 2 0 R >>", b""),
            rc4::Part::Object("<< /Type /Pages /Kids [3 0 R] /Count 1 >>", b""),
            rc4::Part::Object(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] \
                 /Resources << /ExtGState << /G 4 0 R >> >> >>",
                b"",
            ),
            rc4::Part::Object(
                "<< /Type /ExtGState /Note STRING /N [STRING] >>",
                b"a\r\n)b\xff",
            ),
        ],
        &[],
    ))
    .unwrap();
    let result = run(&source, &[ExtractionQuery::new_page(0)]).unwrap();
    let copy = reread(&result);
    let state = (1..20)
        .filter_map(|n| copy.xref().get::<Dict<'_>>(ObjRef::new(n, 0).into()))
        .find(|d| d.contains_key(b"Note"))
        .expect("the state's copy");
    let note = state.get::<hayro_syntax::object::String<'_>>(b"Note");
    assert_eq!(note.unwrap().as_bytes(), b"a\r\n)b\xff");
    let listed = state.get::<Array<'_>>(b"N").unwrap();
    let item = listed.iter::<hayro_syntax::object::String<'_>>().next();
    assert_eq!(item.unwrap().as_bytes(), b"a\r\n)b\xff");
}

#[test]
fn a_self_carried_resource_reports_its_object_number() {
    let source = Pdf::new(fixtures::stream_table(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources 5 0 R >>"
                    .to_vec(),
            ),
        ],
        &[(5, 5, 0)],
        false,
    ))
    .unwrap();
    for query in page_queries(0, [200.0, 200.0]) {
        assert!(
            matches!(run(&source, &[query]), Err(ExtractionError::UnreadablePage(0, id)) if id == ObjRef::new(5, 0))
        );
    }
}

fn shared_page_contents(pages: usize, first: &[u8]) -> Pdf {
    let mut input = pdf_writer::Pdf::new();
    let mut next = Ref::new(1);
    let catalog = next.bump();
    let tree = next.bump();
    let contents = [next.bump(), next.bump()];
    let kids: Vec<_> = (0..pages).map(|_| next.bump()).collect();
    input.catalog(catalog).pages(tree);
    input
        .pages(tree)
        .kids(kids.iter().copied())
        .count(pages as i32);
    for (i, id) in kids.into_iter().enumerate() {
        let mut page = input.page(id);
        page.parent(tree)
            .media_box(pdf_writer::Rect::new(0., 0., 100. + i as f32, 100.))
            .contents_array(contents);
    }
    input
        .stream(contents[0], first)
        .filter(pdf_writer::Filter::FlateDecode);
    input.stream(contents[1], b"Q");
    Pdf::new(input.finish()).unwrap()
}

#[test]
fn streaming_decodes_shared_contents_once_for_twenty_forms() {
    use hayro_syntax::work::TOLD;
    let ops = b"q ".repeat(32768);
    let source = shared_page_contents(20, &fixtures::stored_zlib(&ops, 8192));
    let queries: Vec<_> = (0..20).map(ExtractionQuery::new_xobject).collect();
    let streamed = |queries: &[ExtractionQuery]| {
        let mut next = Ref::new(1);
        let catalog = next.bump();
        let mut out = pdf_writer::StreamingPdf::new(Vec::new(), 1, 7).unwrap();
        TOLD.set(0);
        let result = hayro_write::extract_streaming(
            &source,
            Box::new(|| next.bump()),
            ChunkSettings::default(),
            queries,
            &mut out,
        )
        .unwrap();
        let work = TOLD.get();
        let mut top = pdf_writer::Chunk::new();
        result.write_catalog(&mut top.indirect(catalog).start());
        top.pages(result.page_tree_parent_ref).count(0);
        out.write_chunk(&top).unwrap();
        (
            work,
            result,
            Pdf::new(out.finish(catalog, next.bump()).unwrap()).unwrap(),
        )
    };
    let (one, _, _) = streamed(&queries[..1]);
    let (all, result, copy) = streamed(&queries);
    assert!(one >= ops.len());
    assert_eq!(all, one);
    let expected = [ops.as_slice(), b" Q "].concat();
    for (i, root) in result.root_refs.into_iter().enumerate() {
        let form = get(&copy, root.unwrap());
        assert_eq!(form.decoded().unwrap().as_ref(), expected);
        if i > 0 {
            assert!(matches!(
                form.dict().get_written(b"Length"),
                Some(Written::Number(_))
            ));
        }
        assert_eq!(
            form.dict().get::<Rect>(b"BBox").unwrap().x1,
            100. + i as f64
        );
    }

    let queries = [
        ExtractionQuery::new_user_space_xobject(0, [0., 0., 24., 24.]),
        ExtractionQuery::new_page(1),
    ];
    let (work, result, copy) = streamed(&queries);
    assert_eq!(work, one);
    let chunk = run(&source, &queries).unwrap();
    let from_page = |pdf: &Pdf, root| {
        copied_dict(pdf, root)
            .get::<Stream<'_>>(b"Contents")
            .unwrap()
            .try_raw_data()
            .unwrap()
            .into_owned()
    };
    assert_eq!(
        from_page(&copy, result.root_refs[1].unwrap()),
        from_page(&reread(&chunk), chunk.root_refs[1].unwrap()),
    );
}

#[test]
fn a_failed_shared_contents_write_prevents_finalization() {
    use std::io;

    let queries = [
        ExtractionQuery::new_user_space_xobject(0, [0., 0., 24., 24.]),
        ExtractionQuery::new_page(1),
    ];
    for valid in [true, false] {
        let data = if valid {
            fixtures::stored_zlib(b"q", 16)
        } else {
            b"broken".to_vec()
        };
        let source = shared_page_contents(2, &data);
        let mut next = Ref::new(1);
        let mut sink = BodyWriter {
            fail_on_attempt: Some((2, io::ErrorKind::BrokenPipe)),
            ..Default::default()
        };
        let mut output = pdf_writer::StreamingPdf::new(&mut sink, 1, 7).unwrap();
        let err = hayro_write::extract_streaming(
            &source,
            Box::new(|| next.bump()),
            ChunkSettings::default(),
            &queries,
            &mut output,
        )
        .unwrap_err();
        if valid {
            assert!(
                matches!(err, hayro_write::ExtractToError::Sink(ref e) if e.kind() == io::ErrorKind::BrokenPipe),
                "{err:?}"
            );
        } else {
            assert!(
                matches!(err, hayro_write::ExtractToError::Source(ExtractionError::Content(0, ContentError::Decode(Some(id), _))) if id.obj_number == 3),
                "{err:?}"
            );
        }
        assert!(output.finish(next.bump(), next.bump()).is_err());
    }
}

#[test]
fn shared_contents_keep_each_forms_resources_and_validate_changed_sequences() {
    use flate2::{Compression, write::ZlibEncoder};
    use hayro_syntax::work::TOLD;
    use std::io::Write;
    let page = |contents: &str, logo: u32| {
        format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {contents} /Resources << /XObject << /Logo {logo} 0 R >> >> >>"
    ).into_bytes()
    };
    let mut ops = vec![b' '; 65536];
    ops.extend_from_slice(b"/Logo");
    let mut zip = ZlibEncoder::new(Vec::new(), Compression::fast());
    zip.write_all(&ops).unwrap();
    let zipped = zip.finish().unwrap();
    let source = Pdf::new(fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Count 4 /Kids [3 0 R 4 0 R 5 0 R 6 0 R] >>".to_vec(),
            page("[7 0 R 8 0 R]", 10),
            page("[12 0 R 13 0 R]", 11),
            page("[8 0 R 7 0 R]", 10),
            page("[7 0 R 9 0 R]", 10),
            fixtures::stream("/Filter /FlateDecode", &zipped),
            fixtures::stream("", b"Do"),
            fixtures::stream("/Filter /FlateDecode", b"broken"),
            fixtures::stream("", b"1 g"),
            fixtures::stream("", b"0 g"),
            fixtures::stream("/Filter /FlateDecode", &zipped),
            fixtures::stream("", b"Do"),
        ],
        "",
    ))
    .unwrap();
    let queries = [0, 1, 2, 3].map(ExtractionQuery::new_xobject);
    let work = |qs: &[ExtractionQuery]| {
        TOLD.set(0);
        let result = run(&source, qs).unwrap();
        (TOLD.get(), result)
    };
    let (one, _) = work(&queries[..1]);
    let (two, _) = work(&queries[..2]);
    assert!(
        one >= ops.len() && two == one,
        "decoded bytes: {one}, {two}"
    );
    let (_, result) = work(&queries);
    let copy = reread(&result);
    for (i, color) in [b"1 g", b"0 g"].iter().enumerate() {
        let form = get(&copy, result.root_refs[i].unwrap());
        assert_eq!(
            form.decoded().unwrap().as_ref(),
            [ops.as_slice(), b" Do "].concat()
        );
        let resources = form.dict().get::<Dict<'_>>(b"Resources").unwrap();
        let logos = resources.get::<Dict<'_>>(b"XObject").unwrap();
        assert_eq!(
            logos
                .get::<Stream<'_>>(b"Logo")
                .unwrap()
                .decoded()
                .unwrap()
                .as_ref(),
            *color
        );
    }
    assert_eq!(
        get(&copy, result.root_refs[2].unwrap())
            .decoded()
            .unwrap()
            .as_ref(),
        [b"Do ".as_slice(), &ops, b" "].concat()
    );
    assert!(
        matches!(result.root_refs[3],Err(ExtractionError::Content(3,ContentError::Decode(Some(id),_))) if id.obj_number == 9)
    );
}

#[test]
fn stored_content_requires_direct_decoding_inputs_and_preserves_separators() {
    let source = |contents: &str, dict: &str| {
        Pdf::new(fixtures::one_page(
            200,
            &format!("/Contents {contents}"),
            vec![
                fixtures::stream(dict, b"q"),
                b"1".to_vec(),
                b"<< /Predictor 1 >>".to_vec(),
                b"/FlateDecode".to_vec(),
            ],
        ))
        .unwrap()
    };
    let plain = source("4 0 R", "");
    let array = source("[4 0 R]", "");
    let filter = source("4 0 R", "/Filter /FlateDecode");
    let param = source(
        "4 0 R",
        "/Filter /FlateDecode /DecodeParms << /Predictor 1 >>",
    );
    let key = plain.pages()[0].stored_contents().unwrap();
    assert!(Some(&key) != array.pages()[0].stored_contents().as_ref());
    let filtered = filter.pages()[0].stored_contents().unwrap();
    assert!(key != filtered && Some(&filtered) != param.pages()[0].stored_contents().as_ref());
    for entries in [
        "/Filter 7 0 R",
        "/Filter /FlateDecode /DecodeParms 6 0 R",
        "/Filter /FlateDecode /DecodeParms << /Predictor 5 0 R >>",
        "/F (external)",
    ] {
        assert!(
            source("4 0 R", entries).pages()[0]
                .stored_contents()
                .is_none(),
            "{entries}"
        );
    }
}

#[test]
fn stored_content_compares_repeated_references_across_distinct_copies() {
    let source = |refs: &str| {
        Pdf::new(fixtures::one_page(
            200,
            &format!("/Contents [{}]", refs.repeat(32)),
            vec![fixtures::stream("", b"q Q"); 2],
        ))
        .unwrap()
    };
    let first = source("4 0 R 5 0 R 4 0 R ");
    let copy = source("5 0 R 4 0 R 5 0 R ");
    let different_order = source("5 0 R 4 0 R 4 0 R ");
    let key = first.pages()[0].stored_contents().unwrap();
    assert!(key == copy.pages()[0].stored_contents().unwrap());
    assert!(key != different_order.pages()[0].stored_contents().unwrap());
}

#[test]
fn repeated_content_references_read_the_padded_body_once() {
    use hayro_syntax::work::BODIES_READ;

    let work = |repeats, padding, broken| {
        let data = fixtures::stored_zlib(b"q Q", 3);
        let mut stream = fixtures::stream(
            "/Filter /FlateDecode /DecodeParms << /Predictor 1 >>",
            &data,
        );
        let end = stream.len() - b"endstream".len();
        stream.splice(end..end, std::iter::repeat_n(b' ', padding));
        let tail = if broken { "5 0 R" } else { "" };
        let contents = format!("/Contents [{}{tail}]", "4 0 R ".repeat(repeats));
        let pdf = Pdf::new(fixtures::one_page(
            200,
            &contents,
            vec![stream, fixtures::stream("/Filter /FlateDecode", b"broken")],
        ))
        .unwrap();
        let pages = pdf.pages();
        BODIES_READ.set(0);
        assert!(pages[0].stored_contents().is_some());
        let examined = BODIES_READ.get();
        let result = run(
            &pdf,
            &[
                ExtractionQuery::new_xobject(0),
                ExtractionQuery::new_page(0),
            ],
        )
        .unwrap();
        if broken {
            assert!(
                matches!(result.root_refs[0], Err(ExtractionError::Content(0, ContentError::Decode(Some(id), _))) if id.obj_number == 5)
            );
        } else {
            let copy = reread(&result);
            assert_eq!(
                get(&copy, result.root_refs[0].unwrap())
                    .decoded()
                    .unwrap()
                    .as_ref(),
                b"q Q ".repeat(repeats)
            );
        }
        examined
    };
    let one = work(1, 4096, false);
    let many = work(32, 0, false);
    let combined = work(32, 4096, false);
    assert!(
        combined <= one + many,
        "{combined} body bytes, padded once {one}, unpadded repeats {many}"
    );
    work(32, 4096, true);
}

#[test]
fn streaming_preserves_encrypted_appearances_shared_fonts_and_optional_content() {
    use rc4::Part::{Object, StreamWith};
    let font: Vec<_> = (0_usize..131_089).map(|i| (i ^ (i / 99)) as u8).collect();
    let mut other = font.clone();
    *other.last_mut().unwrap() ^= 1;
    let source = Pdf::new(rc4::file(&[
        Object("<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [9 0 R] /D << /OFF [9 0 R] >> >> >>",b""),
        Object("<< /Type /Pages /Kids [3 0 R] /Count 1 >>",b""),
        Object("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 90 40] /Annots [4 0 R] /Resources << /Font << /F 10 0 R >> >> >>",b""),
        Object("<< /Type /Annot /Subtype /Stamp /Rect [0 0 50 50] /AP << /N 5 0 R >> >>",b""),
        StreamWith("/OC 9 0 R", b"BT /F 9 Tf (stamp) Tj ET"),
        StreamWith("/Length1 131089", &font),
        StreamWith("/Length1 131089", &font),
        StreamWith("/Length1 131089", &other),
        Object("<< /Type /OCG /Name STRING >>",b"layer"),
        Object("<< /Type /Font /A 6 0 R /B 7 0 R /C 8 0 R >>",b""),
    ], &[])).unwrap();
    let mut out = pdf_writer::StreamingPdf::new(Vec::new(), 1, 7).unwrap();
    let mut next = Ref::new(1);
    let catalog = next.bump();
    let result = hayro_write::extract_streaming(
        &source,
        Box::new(|| next.bump()),
        ChunkSettings::default(),
        &[
            ExtractionQuery::new_form(ObjRef::new(5, 0), 0, AT),
            ExtractionQuery::new_page(0),
        ],
        &mut out,
    )
    .unwrap();
    let mut top = pdf_writer::Chunk::new();
    top.pages(result.page_tree_parent_ref)
        .kids([result.root_refs[1].unwrap()])
        .count(1);
    result.write_catalog(&mut top.indirect(catalog).start());
    out.write_chunk(&top).unwrap();
    let copy = Pdf::new(out.finish(catalog, next.bump()).unwrap()).unwrap();
    let catalog = copy.xref().get::<Dict<'_>>(copy.xref().root_id()).unwrap();
    let groups = catalog
        .get::<Dict<'_>>(b"OCProperties")
        .unwrap()
        .get::<Array<'_>>(b"OCGs")
        .unwrap();
    let group = groups.iter::<Dict<'_>>().next().unwrap();
    assert_eq!(
        group
            .get::<hayro_syntax::object::String<'_>>(b"Name")
            .unwrap()
            .as_bytes(),
        b"layer"
    );
    let appearance = get(&copy, result.root_refs[0].unwrap());
    assert_eq!(
        appearance.try_raw_data().unwrap().as_ref(),
        b"BT /F 9 Tf (stamp) Tj ET"
    );
    assert_eq!(
        appearance.dict().get::<[f32; 6]>(b"Matrix"),
        Some(AT.matrix)
    );
    assert!(!appearance.dict().contains_key(b"OC"));
    let font_dict = appearance
        .dict()
        .get::<Dict<'_>>(b"Resources")
        .unwrap()
        .get::<Dict<'_>>(b"Font")
        .unwrap()
        .get::<Dict<'_>>(b"F")
        .unwrap();
    let id = |k| match font_dict.get_written(k).unwrap() {
        Written::Ref(r) => r,
        _ => panic!(),
    };
    assert_eq!(id(b"A"), id(b"B"));
    assert_ne!(id(b"A"), id(b"C"));
    for (name, expected) in [(b"A", font), (b"C", other)] {
        assert_eq!(
            font_dict
                .get::<Stream<'_>>(name)
                .unwrap()
                .try_raw_data()
                .unwrap()
                .as_ref(),
            expected
        );
    }
}

#[test]
fn streaming_body_io_errors_reach_the_caller_and_prevent_finalization() {
    use hayro_syntax::work::TOLD;
    use std::{cell::Cell, io};

    struct RejectBody<'a>(bool, &'a Cell<usize>);
    impl io::Write for RejectBody<'_> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.0 {
                self.1.set(TOLD.get());
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "body rejected"));
            }
            self.0 = data.ends_with(b"\nstream\n");
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let body: Vec<_> = (0..32_768_u32)
        .flat_map(|i| md5::compute(i.to_le_bytes()).0)
        .collect();
    let source = Pdf::new(fixtures::one_page(
        32,
        "/Contents [4 0 R 5 0 R]",
        vec![
            fixtures::stream("/Filter /FlateDecode", &fixtures::stored_zlib(&body, 8192)),
            b"<< /Broken >".to_vec(),
            fixtures::stream("/BBox [0 0 32 32]", b"q Q"),
        ],
    ))
    .unwrap();
    for query in [
        ExtractionQuery::new_form(ObjRef::new(6, 0), 0, AT),
        ExtractionQuery::new_page(0),
        ExtractionQuery::new_xobject(0),
    ] {
        let rejected_at = Cell::new(usize::MAX);
        let mut output =
            pdf_writer::StreamingPdf::new(RejectBody(false, &rejected_at), 1, 7).unwrap();
        let mut next = Ref::new(1);
        TOLD.set(0);
        let (failed, lost) = source.xref().watch(|| {
            hayro_write::extract_streaming(
                &source,
                Box::new(|| next.bump()),
                ChunkSettings::default(),
                &[query],
                &mut output,
            )
        });
        let Err(hayro_write::ExtractToError::Sink(error)) = failed else {
            panic!("{failed:?}")
        };
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "body rejected");
        assert_eq!(lost, None);
        assert!(rejected_at.get() < body.len());
        assert_eq!(TOLD.get(), rejected_at.get());
        assert!(output.finish(next.bump(), next.bump()).is_err());
    }
}

#[test]
fn required_stream_failure_after_a_page_chunk_prevents_finalization() {
    let source = graph(11, |_| {
        fixtures::stream("/F (external) /ColorSpace 13 0 R", b"x")
    });
    let mut bytes = Vec::new();
    let mut output = pdf_writer::StreamingPdf::new(&mut bytes, 1, 7).unwrap();
    let mut next = Ref::new(1);
    let failed = hayro_write::extract_streaming(
        &source,
        Box::new(|| next.bump()),
        ChunkSettings::default(),
        &[ExtractionQuery::new_page(0)],
        &mut output,
    );
    assert!(
        matches!(failed, Err(hayro_write::ExtractToError::Source(ExtractionError::StreamData(id, _))) if id == ObjRef::new(11, 0))
    );
    assert!(output.finish(next.bump(), next.bump()).is_err());
    assert!(bytes.windows(11).any(|s| s == b"/Type /Page"));
    assert!(!bytes.windows(4).any(|s| s == b"xref"));
}

#[derive(Default)]
struct BodyWriter {
    bytes: Vec<u8>,
    body_attempts: usize,
    fail_on_attempt: Option<(usize, std::io::ErrorKind)>,
}

impl std::io::Write for BodyWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.bytes.ends_with(b"\nstream\n") {
            self.body_attempts += 1;
            if let Some((attempt, kind)) = self.fail_on_attempt
                && self.body_attempts == attempt
            {
                return Err(kind.into());
            }
        }
        self.bytes.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn streamed_page_content_errors_keep_the_source_cause() {
    let source = graph(5, |_| fixtures::stream("/F (external)", b"x"));
    for query in [
        ExtractionQuery::new_page(0),
        ExtractionQuery::new_xobject(0),
    ] {
        let mut next = Ref::new(1);
        let mut sink = BodyWriter::default();
        let mut output = pdf_writer::StreamingPdf::new(&mut sink, 1, 7).unwrap();
        let failed = hayro_write::extract_streaming(
            &source,
            Box::new(|| next.bump()),
            ChunkSettings::default(),
            &[query],
            &mut output,
        );
        assert!(
            matches!(failed, Err(hayro_write::ExtractToError::Source(ExtractionError::Content(0, ContentError::Decode(Some(id), _)))) if id.obj_number == 5)
        );
        assert!(output.finish(next.bump(), next.bump()).is_err());
        assert_eq!(sink.body_attempts, 0);
        assert!(sink.bytes.ends_with(b"\nstream\n"));
    }
}

#[test]
fn streamed_page_retries_an_interrupted_compressor_finish() {
    let source = Pdf::new(fixtures::one_page(
        32,
        "/Contents 4 0 R",
        vec![fixtures::stream("", b"q Q")],
    ))
    .unwrap();
    let mut next = Ref::new(1);
    let catalog = next.bump();
    let mut output = pdf_writer::StreamingPdf::new(
        BodyWriter {
            fail_on_attempt: Some((1, std::io::ErrorKind::Interrupted)),
            ..Default::default()
        },
        1,
        7,
    )
    .unwrap();
    let result = hayro_write::extract_streaming(
        &source,
        Box::new(|| next.bump()),
        ChunkSettings::default(),
        &[ExtractionQuery::new_page(0)],
        &mut output,
    )
    .unwrap();
    let mut top = pdf_writer::Chunk::new();
    top.pages(result.page_tree_parent_ref)
        .kids([result.root_refs[0].unwrap()])
        .count(1);
    result.write_catalog(&mut top.indirect(catalog).start());
    output.write_chunk(&top).unwrap();
    let sink = output.finish(catalog, next.bump()).unwrap();
    assert_eq!(sink.body_attempts, 2);
    let copy = Pdf::new(sink.bytes).unwrap();
    assert_eq!(copy.pages()[0].try_page_stream().unwrap(), b"q Q");
}

#[test]
fn streaming_matches_chunk_extraction_for_aes_and_indirect_lengths() {
    let aes =
        Pdf::new(include_bytes!("../../tests/pdfs/custom/encrypted_aes_128.pdf").to_vec()).unwrap();
    let indirect = Pdf::new(fixtures::one_page(
        200,
        "/Contents 4 0 R",
        vec![
            b"<< /Length 5 0 R >>\nstream\nq %endstream Q\nendstream".to_vec(),
            b"14".to_vec(),
        ],
    ))
    .unwrap();
    for (source, id) in [(aes, 3), (indirect, 4)] {
        let source_id = ObjRef::new(id, 0);
        let expected = source.pages()[0].try_page_stream().unwrap();
        assert!(!expected.is_empty());
        let queries = [ExtractionQuery::new_form(source_id, 0, AT)];
        let extracted = run(&source, &queries).unwrap();
        let buffered = reread(&extracted);
        let mut next = Ref::new(1);
        let catalog = next.bump();
        let mut output = pdf_writer::StreamingPdf::new(Vec::new(), 1, 7).unwrap();
        let result = hayro_write::extract_streaming(
            &source,
            Box::new(|| next.bump()),
            ChunkSettings::default(),
            &queries,
            &mut output,
        )
        .unwrap();
        let mut top = pdf_writer::Chunk::new();
        result.write_catalog(&mut top.indirect(catalog).start());
        top.pages(result.page_tree_parent_ref).count(0);
        output.write_chunk(&top).unwrap();
        let streamed = Pdf::new(output.finish(catalog, next.bump()).unwrap()).unwrap();
        for (pdf, id) in [
            (&buffered, extracted.root_refs[0].unwrap()),
            (&streamed, result.root_refs[0].unwrap()),
        ] {
            let form = get(pdf, id);
            assert_eq!(form.try_raw_data().unwrap().as_ref(), expected);
            assert_eq!(form.dict().get::<usize>("Length"), Some(expected.len()));
        }
    }
}
