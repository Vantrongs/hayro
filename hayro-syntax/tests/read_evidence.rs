//! Persistent read evidence.
use hayro_syntax::{
    Pdf,
    evidence::{ReadEvidence, ReadIssue},
    object::{ObjectIdentifier, Stream},
};
#[path = "forward/fixtures.rs"]
#[allow(dead_code)]
mod fixtures;

#[test]
fn length_evidence_survives_repeated_reads() {
    let source = fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [] /Count 0 >>".to_vec(),
            b"<< /Length 99 >>\nstream\nabc\nendstream".to_vec(),
        ],
        "",
    );
    let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
    let id = ObjectIdentifier::new(3, 0);
    for _ in 0..2 {
        let stream: Stream<'_> = pdf.xref().get(id).unwrap();
        assert_eq!(stream.decoded_strict().unwrap().as_ref(), b"abc");
        assert_eq!(
            evidence.snapshot(),
            vec![ReadEvidence {
                object: Some(id),
                kind: ReadIssue::StreamLength {
                    declared: Some(99),
                    recovered: 4,
                    payload: 3
                }
            }]
        );
    }
}

use hayro_syntax::evidence::Admission;
use hayro_syntax::object::stream::ImageDecodeParams;

fn image_file(body: Vec<u8>) -> Vec<u8> {
    fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
            body,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] >>".to_vec(),
        ],
        "",
    )
}

#[test]
fn complete_samples_distinguish_integrity_from_a_bad_trailer() {
    let clean = fixtures::stored_zlib(&[7; 96], 32);
    let mut checksum = clean.clone();
    *checksum.last_mut().unwrap() ^= 1;
    let mut invalid = clean[..clean.len() - 4].to_vec();
    invalid[2 + 2 * (5 + 32)] = 0;
    invalid.extend([7, 0, 0, 0, 0]);
    for (input, expected) in [
        (&clean[..], Admission::Intact),
        (&clean[..clean.len() - 4], Admission::ConsentRequired),
        (&checksum, Admission::ConsentRequired),
        (&invalid, Admission::Corrupt),
        (&clean[..12], Admission::Corrupt),
    ] {
        let (pdf, log) = Pdf::with_evidence(
            image_file(fixtures::stream("/Filter /FlateDecode", input)),
            "",
        )
        .unwrap();
        let image: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
        assert_eq!(
            image.verify_flate_samples(96, &|_| true).is_ok(),
            expected != Admission::Corrupt
        );
        assert_eq!(log.admission(), expected);
    }
}

#[test]
fn xref_rebuild_and_page_count_drop_require_consent() {
    let clean = image_file(fixtures::stream("", b""));
    for token in [b"startxref".as_slice(), b"/Count 1"] {
        let mut data = clean.clone();
        let i = data.windows(token.len()).position(|v| v == token).unwrap();
        let expected = if token == b"startxref" {
            data[i] = b'_';
            ReadIssue::RebuiltXref
        } else {
            data[i + 7] = b'2';
            ReadIssue::PageCount {
                declared: Some(2),
                actual: 1,
            }
        };
        let (pdf, log) = Pdf::with_evidence(data, "").unwrap();
        assert_eq!(pdf.pages().len(), 1);
        assert!(log.snapshot().iter().any(|e| e.kind == expected));
        assert_eq!(log.admission(), Admission::ConsentRequired);
    }
}

#[test]
fn a_listed_page_lost_in_the_rebuild_requires_consent() {
    let page = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] >>";
    let mut file = fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
            page.to_vec(),
            page.to_vec(),
        ],
        "",
    );
    let pos = file.windows(7).position(|w| w == b"4 0 obj").unwrap();
    file[pos..pos + 7].fill(b' ');
    let (pdf, journal) = Pdf::with_evidence(file, "").unwrap();
    assert_eq!(pdf.pages().len(), 1);
    let events = journal.snapshot();
    assert!(events.contains(&ReadEvidence {
        object: Some(ObjectIdentifier::new(4, 0)),
        kind: ReadIssue::MissingObject
    }));
    assert!(events.contains(&ReadEvidence {
        object: Some(ObjectIdentifier::new(2, 0)),
        kind: ReadIssue::PageCount {
            declared: Some(2),
            actual: 1
        }
    }));
    assert_eq!(journal.admission(), Admission::ConsentRequired);
}

#[test]
fn captured_filters_keep_omissions_and_parameter_fallbacks() {
    let body = fixtures::stream(
        "/Filter [/Unknown /ASCIIHexDecode] /DecodeParms [null 7]",
        b"41>",
    );
    let (pdf, log) = Pdf::with_evidence(image_file(body), "").unwrap();
    let id = ObjectIdentifier::new(3, 0);
    let stream: Stream<'_> = pdf.xref().get(id).unwrap();
    let capture = stream.to_owned_stream();
    let original = log.snapshot();
    for kind in [ReadIssue::UnknownFilter(0), ReadIssue::InvalidParameters(1)] {
        assert!(original.contains(&ReadEvidence {
            object: Some(id),
            kind
        }));
    }
    assert_eq!(&*capture.get().unwrap().decoded_data().unwrap(), b"A");
    assert_eq!(log.snapshot(), original);
    assert_eq!(log.admission(), Admission::Corrupt);
}

#[cfg(feature = "images")]
fn gray_restart_scan(entropy: u8, extra: &[u8]) -> Vec<u8> {
    let mut data = vec![255, 216];
    let mut segment = |marker: u8, body: &[u8]| {
        data.extend([255, marker]);
        data.extend((body.len() as u16 + 2).to_be_bytes());
        data.extend(body);
    };
    let mut quant = vec![1; 65];
    quant[0] = 0;
    segment(219, &quant);
    segment(192, &[8, 0, 8, 0, 8, 1, 1, 17, 0]);
    let mut huffman = vec![0; 18];
    huffman[1] = 1;
    segment(196, &huffman);
    huffman[0] = 16;
    segment(196, &huffman);
    segment(221, &[0, 1]);
    segment(218, &[1, 1, 0, 0, 63, 0]);
    data.push(entropy);
    data.extend(extra);
    data.extend([255, 217]);
    data
}

#[cfg(feature = "images")]
#[test]
fn paired_length_recoveries_require_complete_entropy_inside_and_outside_the_frame() {
    let params = ImageDecodeParams {
        width: 8,
        height: 8,
        num_components: Some(1),
        ..Default::default()
    };
    for (sample, tail, width, fits, expected) in [
        (
            63,
            &[255, 208, 63][..],
            8,
            true,
            Admission::HarmlesslyRecovered,
        ),
        (128, &[255, 208, 63], 8, true, Admission::Corrupt),
        (63, &[255, 208, 128], 8, true, Admission::Corrupt),
        (63, &[255, 208, 63, 1], 8, true, Admission::Corrupt),
        (63, &[], 7, true, Admission::Corrupt),
        (63, &[], 8, false, Admission::OOM),
    ] {
        let jpeg = gray_restart_scan(sample, tail);
        let mut body = b"<< /Filter /DCTDecode /Length 999 >>\nstream\n".to_vec();
        body.extend(jpeg);
        body.extend(b"\nendstream");
        let (pdf, log) = Pdf::with_evidence(image_file(body), "").unwrap();
        let stream: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
        let mut pixels = vec![];
        let result = stream.verify_jpeg_rows(
            &ImageDecodeParams {
                width,
                ..params.clone()
            },
            &|_| fits,
            &mut |row| pixels.extend_from_slice(row),
        );
        if expected == Admission::HarmlesslyRecovered {
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(pixels, [128; 64]);
        } else {
            assert!(result.is_err());
        }
        assert_eq!(log.admission(), expected);
    }
}

#[cfg(feature = "images")]
#[test]
fn a_truncated_in_frame_scan_is_corrupt() {
    let mut jpeg = gray_restart_scan(63, &[]);
    jpeg.truncate(jpeg.len() - 3);
    let (pdf, evidence) = Pdf::with_evidence(
        image_file(fixtures::stream("/Filter /DCTDecode", &jpeg)),
        "",
    )
    .unwrap();
    let stream: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
    let params = ImageDecodeParams {
        width: 8,
        height: 8,
        num_components: Some(1),
        ..Default::default()
    };
    assert!(
        stream
            .verify_jpeg_rows(&params, &|_| true, &mut |_| {})
            .is_err()
    );
    assert_eq!(evidence.admission(), Admission::Corrupt);
}

#[cfg(feature = "images")]
#[test]
fn partial_fax_and_missing_jpx_eoc_are_rejected_in_evidence_mode() {
    // One unsigned component, one reversible 1x1 tile, and a complete packet without EOC.
    let mut jpx = vec![0xff, 0x4f];
    let mut segment = |marker, bytes: &[u8]| {
        jpx.extend([0xff, marker]);
        jpx.extend((2 + bytes.len() as u16).to_be_bytes());
        jpx.extend(bytes);
    };
    let mut siz = vec![0, 0];
    for coordinate in [1_u32, 1, 0, 0, 1, 1, 0, 0] {
        siz.extend(coordinate.to_be_bytes());
    }
    siz.extend([0, 1, 7, 1, 1]);
    segment(0x51, &siz);
    segment(0x52, &[0, 0, 0, 1, 0, 0, 4, 4, 0, 1]);
    segment(0x5c, &[0x40, 0x40]);
    segment(0x90, &[0, 0, 0, 0, 0, 17, 0, 1]);
    jpx.extend([0xff, 0x93, 0xc0, 0x21, 0x03]);
    for (dict, data, height) in [
        (
            "/Filter /CCITTFaxDecode /DecodeParms << /Columns 8 /Rows 2 >>",
            &[0x35, 0x14][..],
            2,
        ),
        ("/Filter /JPXDecode", &jpx[..], 0),
    ] {
        let data = image_file(fixtures::stream(dict, data));
        let ordinary = Pdf::new(data.clone()).unwrap();
        let (strict, evidence) = Pdf::with_evidence(data, "").unwrap();
        for (pdf, ok) in [(&ordinary, true), (&strict, false)] {
            let stream: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
            let params = ImageDecodeParams {
                height,
                num_components: Some(1),
                ..Default::default()
            };
            assert_eq!(stream.decoded_image(&params).is_ok(), ok, "{dict}");
        }
        assert_eq!(evidence.admission(), Admission::Corrupt);
    }
}

#[test]
fn listed_object_that_cannot_be_rebuilt_retains_its_id() {
    let mut source = image_file(fixtures::stream("", b"q Q"));
    let at = source.windows(7).position(|w| w == b"3 0 obj").unwrap();
    source[at..at + 7].fill(b' ');
    let (_, events) = Pdf::with_evidence(source, "").unwrap();
    assert!(events.snapshot().contains(&ReadEvidence {
        object: Some(ObjectIdentifier::new(3, 0)),
        kind: ReadIssue::MissingObject
    }));
    assert_eq!(events.admission(), Admission::ConsentRequired);
}

#[test]
fn operation_errors_survive_a_cached_read() {
    for (parts, kind, id) in [
        ("3 0 R", ReadIssue::Operation(2), 4),
        ("[3 0 R 9 0 R]", ReadIssue::PageContent, 9),
    ] {
        let data = fixtures::file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
                fixtures::stream("", b"q 1"),
                format!("<< /Type /Page /Parent 2 0 R /Contents {parts} >>").into_bytes(),
            ],
            "",
        );
        let (pdf, events) = Pdf::with_evidence(data, "").unwrap();
        let expected = ReadEvidence {
            object: Some(ObjectIdentifier::new(id, 0)),
            kind,
        };
        for _ in 0..2 {
            assert_eq!(pdf.pages()[0].operations().unwrap_err(), expected);
            assert!(events.snapshot().contains(&expected));
        }
    }
}

#[test]
fn page_tree_root_requires_pages_and_omits_parent() {
    for root in [
        "<< /Type /Page /MediaBox [0 0 8 8] >>",
        "<< /Type /Pages /Count 1 /Kids [3 0 R] /Parent 2 0 R >>",
    ] {
        let source = fixtures::file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                root.as_bytes().to_vec(),
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] >>".to_vec(),
            ],
            "",
        );
        let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
        assert_eq!(pdf.pages().len(), 1);
        assert!(
            evidence.snapshot().contains(&ReadEvidence {
                object: Some(ObjectIdentifier::new(2, 0)),
                kind: ReadIssue::PageTree,
            }),
            "{root}"
        );
    }
}

#[test]
fn parent_matches_each_listed_page_occurrence() {
    let source = fixtures::file(
        &[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>".to_vec(),
            b"<< /Type /Pages /Parent 2 0 R /Kids [5 0 R] /Count 1 /MediaBox [0 0 30 30] >>"
                .to_vec(),
            b"<< /Type /Pages /Parent 3 0 R /Kids [5 0 R] /Count 1 /MediaBox [0 0 40 40] >>"
                .to_vec(),
            b"<< /Type /Page /Parent 3 0 R >>".to_vec(),
        ],
        "",
    );
    let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
    assert_eq!(pdf.pages()[0].media_box().width(), 30.);
    assert_eq!(pdf.pages()[1].media_box().width(), 40.);
    for id in [4, 5] {
        assert!(evidence.snapshot().contains(&ReadEvidence {
            object: Some(ObjectIdentifier::new(id, 0)),
            kind: ReadIssue::PageTree
        }));
    }
}

#[test]
fn filter_pairing_is_recorded_before_reading_any_samples() {
    let source = image_file(fixtures::stream(
        "/Filter [/FlateDecode /Other] /DecodeParms [3]",
        &[],
    ));
    let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
    let id = ObjectIdentifier::new(3, 0);
    let stream: Stream<'_> = pdf.xref().get(id).unwrap();
    let _plan = stream.filter_entries();
    for kind in [
        ReadIssue::UnpairedParameters,
        ReadIssue::InvalidParameters(0),
        ReadIssue::UnknownFilter(1),
    ] {
        assert!(evidence.snapshot().contains(&ReadEvidence {
            object: Some(id),
            kind
        }));
    }
}

#[test]
fn ordinary_streams_use_filter_and_decode_parms() {
    for (entries, issue) in [
        ("/F /FlateDecode /Filter 5", ReadIssue::UnknownFilter(0)),
        (
            "/F /FlateDecode /Filter /FlateDecode /DP << >> /DecodeParms 5",
            ReadIssue::InvalidParameters(0),
        ),
    ] {
        let (pdf, evidence) =
            Pdf::with_evidence(image_file(fixtures::stream(entries, &[])), "").unwrap();
        let id = ObjectIdentifier::new(3, 0);
        let stream: Stream<'_> = pdf.xref().get(id).unwrap();
        assert_eq!(stream.filter_entries().key, b"Filter");
        assert!(evidence.snapshot().contains(&ReadEvidence {
            object: Some(id),
            kind: issue
        }));
    }
}

#[test]
fn indirect_null_filter_parameters_are_empty() {
    for filter in ["/Filter [/FlateDecode] /DecodeParms 4 0 R", "/Filter 4 0 R"] {
        let source = fixtures::file(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [] /Count 0 >>".to_vec(),
                fixtures::stream(filter, b""),
                b"null".to_vec(),
            ],
            "",
        );
        let (pdf, evidence) = Pdf::with_evidence(source, "").unwrap();
        let stream: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
        assert!(
            stream
                .filter_entries()
                .entries()
                .all(|e| e.params().is_empty())
        );
        assert!(evidence.snapshot().is_empty(), "{:?}", evidence.snapshot());
    }
}

fn xref_flate(filter: &str, data: &[u8]) -> Vec<u8> {
    let mut pdf = image_file(b"null".to_vec());
    let prev = pdf.windows(5).position(|w| w == b"xref\n").unwrap();
    let offset = pdf.len();
    pdf.extend(b"5 0 obj\n");
    pdf.extend(fixtures::stream(
        &format!("/Type /XRef /Size 6 /W [1 1 1] /Index [0 1] /Root 1 0 R /Prev {prev} {filter}"),
        data,
    ));
    pdf.extend(format!("\nendobj\nstartxref\n{offset}\n%%EOF").bytes());
    pdf
}

#[test]
fn flate_framing_applies_to_image_and_xref_streams() {
    for (predictor, data, valid) in [
        (1, fixtures::stored_zlib(&[0; 3], 8), true),
        (1, fixtures::stored_zlib(&[0; 3], 8).repeat(2), false),
        (15, fixtures::stored_zlib(&[0; 4], 8), true),
        (1, fixtures::stored_zlib(&[0; 4], 8), false),
        (15, fixtures::stored_zlib(&[0; 6], 8), false),
        (15, fixtures::stored_zlib(&[0; 8], 8), false),
        (
            15,
            fixtures::stored_zlib(&[0, 0, 0, 0, 5, 0, 0, 0], 8),
            false,
        ),
        (2, fixtures::stored_zlib(&[0; 4], 8), false),
    ] {
        let filter =
            format!("/Filter /FlateDecode /DecodeParms << /Predictor {predictor} /Columns 3 >>");
        let (pdf, log) =
            Pdf::with_evidence(image_file(fixtures::stream(&filter, &data)), "").unwrap();
        let image: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
        assert_eq!(image.verify_flate_samples(3, &|_| true).is_ok(), valid);
        assert_eq!(log.admission() == Admission::Intact, valid);
        let (_pdf, log) = Pdf::with_evidence(xref_flate(&filter, &data), "").unwrap();
        assert_eq!(
            log.admission() == Admission::Intact,
            valid,
            "{:?}",
            log.snapshot()
        );
        if !valid {
            assert!(log.snapshot().contains(&ReadEvidence {
                object: Some(ObjectIdentifier::new(5, 0)),
                kind: ReadIssue::InvalidSamples
            }));
        }
    }
    let mut wide = xref_flate("", &[0; 4]);
    let at = wide.windows(6).position(|w| w == b"/W [1 ").unwrap();
    wide[at + 4] = b'2';
    let (_, log) = Pdf::with_evidence(wide, "").unwrap();
    assert_eq!(log.admission(), Admission::Intact);

    let source = xref_flate("/Filter /FlateDecode", &fixtures::stored_zlib(&[0; 3], 8));
    assert!(matches!(
        Pdf::with_evidence_budget(source, "", 8),
        Err(hayro_syntax::LoadPdfError::OutOfMemory)
    ));
}

#[cfg(feature = "images")]
#[test]
fn progressive_first_scan_boundary() {
    let source = include_bytes!("fixtures/progressive-65x67.jpg");
    let sos = source.windows(2).position(|w| w == [255, 218]).unwrap();
    let start = sos + 2 + usize::from(u16::from_be_bytes([source[sos + 2], source[sos + 3]]));
    let end = start
        + source[start..]
            .windows(2)
            .position(|w| w[0] == 255 && w[1] != 0 && !(208..=215).contains(&w[1]))
            .unwrap();
    let mut extra = source.to_vec();
    extra.insert(end, 37);
    for (jpeg, valid) in [(source.as_slice(), true), (&extra, false)] {
        let (pdf, _) =
            Pdf::with_evidence(image_file(fixtures::stream("/Filter /DCTDecode", jpeg)), "")
                .unwrap();
        let image: Stream<'_> = pdf.xref().get(ObjectIdentifier::new(3, 0)).unwrap();
        let params = ImageDecodeParams {
            width: 65,
            height: 67,
            ..Default::default()
        };
        assert_eq!(
            image
                .verify_jpeg_rows(&params, &|_| true, &mut |_| {})
                .is_ok(),
            valid
        );
    }
}

#[test]
fn object_stream_framing_applies_during_lookup_and_reconstruction() {
    for rebuild in [false, true] {
        let single = fixtures::stored_zlib(b"6 0 42", 8);
        for (data, valid) in [(single.as_slice(), true), (&single.repeat(2), false)] {
            let mut pdf = image_file(fixtures::stream(
                "/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode",
                data,
            ));
            let prev = pdf.windows(5).position(|v| v == b"xref\n").unwrap();
            let offset = pdf.len();
            pdf.extend(b"5 0 obj\n");
            pdf.extend(fixtures::stream(
                &format!("/Type /XRef /Size 7 /Index [6 1] /W [1 1 1] /Root 1 0 R /Prev {prev}"),
                &[2, 3, 0],
            ));
            let start = if rebuild { 999999 } else { offset };
            pdf.extend(format!("\nendobj\nstartxref\n{start}\n%%EOF").bytes());
            let (pdf, log) = Pdf::with_evidence(pdf, "").unwrap();
            assert_eq!(
                pdf.xref().get::<u32>(ObjectIdentifier::new(6, 0)),
                valid.then_some(42)
            );
            assert_eq!(
                log.snapshot().contains(&ReadEvidence {
                    object: Some(ObjectIdentifier::new(3, 0)),
                    kind: ReadIssue::InvalidSamples
                }),
                !valid,
                "{:?}",
                log.snapshot()
            );
        }
    }
}
