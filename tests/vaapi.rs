//! The VA-API backend (AMD and Intel GPUs on Linux), each picture compared with a software
//! decoder's (`<fixture>.md5`, ffmpeg's framemd5 of yuv420p or yuv420p10le). Skipped without a
//! VA-API GPU; `ALHAZEN_VAAPI_ANY_DRIVER=1` runs it on NVIDIA's VA-API driver too.
#![cfg(all(target_os = "linux", feature = "vaapi", feature = "native"))]

use alhazen_core::backend::Registry;
use alhazen_core::decode::{DecodedFrame, VideoDecoder, YuvPlanes};
use alhazen_core::demux::StreamKind;
use alhazen_core::output::OutputPrefs;
use alhazen_core::vaapi::VaapiVideoDecoder;
use alhazen_core::Source;
use md5::{Digest, Md5};

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// Each picture's MD5, hashed as ffmpeg's framemd5 hashes yuv420p (or yuv420p10le).
fn md5s(name: &str, ten_bit: bool) -> Vec<String> {
    let source = Source::parse(&fixture(name)).unwrap();
    let mut src = source.open().unwrap();
    let format = alhazen_core::demux::probe(src.as_mut()).unwrap().unwrap();
    let mut d = Registry::empty_with_native().open_demuxer(&source, format, src, None).unwrap();
    let s = d.streams().iter().find(|s| s.kind == StreamKind::Video).unwrap().clone();
    let mut dec = VaapiVideoDecoder::new(&s, OutputPrefs { ten_bit, ..Default::default() }).unwrap();
    let mut out = vec![];
    let mut take = |f: DecodedFrame| {
        let DecodedFrame::Yuv(f) = f else { panic!("{name}: a copied picture") };
        let mut md5 = Md5::new();
        match &f.planes {
            YuvPlanes::U8(p) => p.iter().for_each(|p| md5.update(p)),
            YuvPlanes::U16(p) => p.iter().flatten().for_each(|s| md5.update(s.to_le_bytes())),
        }
        out.push(md5.finalize().iter().map(|b| format!("{b:02x}")).collect());
    };
    while let Some(p) = d.next_packet().unwrap() {
        if p.stream == s.id {
            dec.send_packet(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            while let Some(f) = dec.receive_frame().unwrap() {
                take(f);
            }
        }
    }
    dec.send_eof();
    while let Some(f) = dec.receive_frame().unwrap() {
        take(f);
    }
    out
}

fn expected(name: &str) -> Vec<String> {
    std::fs::read_to_string(fixture(&format!("{name}.md5"))).unwrap().lines().map(str::to_owned).collect()
}

#[test]
fn hevc_matches_a_software_decoder_picture_for_picture() {
    if !alhazen_core::vaapi::available() {
        eprintln!("skipped: no VA-API GPU");
        return;
    }
    for (name, ten_bit) in [("hevc.mkv", false), ("hevc_10bit.mp4", true)] {
        assert_eq!(md5s(name, ten_bit), expected(name), "{name}");
    }
}

#[test]
fn av1_matches_a_software_decoder_picture_for_picture() {
    if !alhazen_core::vaapi::available() {
        eprintln!("skipped: no VA-API GPU");
        return;
    }
    // av1_global_motion.mkv: rotation-and-zoom global motion, whose parameters are coded with
    // decode_subexp() (5.9.28); a parser that gets it wrong gets every picture after the first off.
    for (name, ten_bit) in [("av1.mp4", false), ("hdr_pq_av1.mkv", true), ("av1_global_motion.mkv", false)] {
        assert_eq!(md5s(name, ten_bit), expected(name), "{name}");
    }
}
