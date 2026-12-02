//! Independent, full-resolution scan recovery probe.
#![cfg(feature = "images")]

use hayro_syntax::{
    Pdf,
    evidence::{Admission, ReadEvidence, ReadIssue},
    object::stream::{DecodeFailure, ImageDecodeParams, JpegRows},
    object::{Dict, Object, Stream},
};
use std::{
    borrow::Cow,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

fn pixels(mut rows: JpegRows<'_>) -> Result<Vec<u8>, DecodeFailure> {
    let mut result = Vec::new();
    let mut buf = vec![0; rows.stride() * 8];
    loop {
        let n = rows.read(&mut buf).ok_or(DecodeFailure::ImageDecode)?;
        if n == 0 {
            break;
        }
        result.extend_from_slice(&buf[..rows.stride() * n]);
    }
    Ok(result)
}

#[test]
#[ignore = "requires a read-only external scan and Pillow oracle"]
fn external_scan() {
    let path = PathBuf::from(std::env::var_os("HAYRO_TEST_SCAN").unwrap());
    let file = std::fs::read(path).unwrap();
    let (pdf, evidence) = Pdf::with_evidence(file.clone(), "").unwrap();
    let stream = pdf
        .objects()
        .into_iter()
        .filter_map(Object::into_stream)
        .find(|s| s.dict().get::<u32>(b"Width").is_some())
        .unwrap();
    let params = ImageDecodeParams {
        width: stream.dict().get(b"Width").unwrap(),
        height: stream.dict().get(b"Height").unwrap(),
        num_components: Some(3),
        ..Default::default()
    };
    let jpeg = stream.try_raw_data().unwrap();
    let in_frame =
        pixels(JpegRows::new(Cow::Borrowed(&jpeg), &Dict::default(), &params, None).unwrap())
            .unwrap();
    let reference = "from PIL import Image; import io,sys; sys.stdout.buffer.write(Image.open(io.BytesIO(sys.stdin.buffer.read())).convert('RGB').tobytes())";
    let mut child = Command::new(std::env::var_os("HAYRO_TEST_PYTHON").unwrap())
        .args(["-B", "-c", reference])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&jpeg).unwrap();
    let mut oracle = vec![];
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut oracle)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(oracle.len(), in_frame.len());
    assert_eq!(
        oracle
            .as_chunks::<3>()
            .0
            .iter()
            .zip(in_frame.as_chunks::<3>().0)
            .filter(|(a, b)| a != b)
            .count(),
        0,
        "full-resolution pixel mismatches"
    );
    for (label, cut) in [
        ("original", None),
        ("damaged", jpeg.windows(2).position(|w| w == [255, 208])),
    ] {
        let mut file = file.clone();
        if let Some(end) = cut {
            let at = file.windows(2).position(|w| w == [255, 216]).unwrap();
            file[at + end - 64..at + end].fill(0xff);
        }
        let (pdf, observations) = Pdf::with_evidence(file, "").unwrap();
        let image: Stream<'_> = pdf.xref().get(stream.obj_id()).unwrap();
        let mut offset = 0;
        let result = image.verify_jpeg_rows(&params, &|_| true, &mut |row| {
            assert_eq!(Some(row), oracle.get(offset..offset + row.len()));
            offset += row.len();
        });
        let issues = observations.snapshot();
        if label == "original" {
            assert!(result.is_ok(), "{result:?}: {issues:?}");
            assert_eq!(offset, oracle.len());
            assert_eq!(observations.admission(), Admission::HarmlesslyRecovered);
            assert!(
                issues
                    .iter()
                    .any(|e| e.kind == ReadIssue::VerifiedJpegTail(9))
            );
        } else {
            assert!(result.is_err());
            assert_eq!(observations.admission(), Admission::Corrupt);
        }
        assert!(issues.contains(&ReadEvidence {
            object: Some(image.obj_id()),
            kind: ReadIssue::StreamLength {
                declared: Some(597369),
                recovered: 597021,
                payload: 597020
            }
        }));
    }
    assert_eq!(evidence.admission(), Admission::ConsentRequired);
}
