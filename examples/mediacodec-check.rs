//! `mediacodec-check <file>`: decodes a file's video with the phone's own decoder (MediaCodec) and
//! prints each picture's MD5, as `ffmpeg -i <file> -f framemd5 -pix_fmt yuv420p -` would, so the
//! two can be compared line by line. Then a summary: pictures, time, the decoder.
//! `ALHAZEN_TEN_BIT=1` keeps 10-bit pictures' samples, hashed as `-pix_fmt yuv420p10le` hashes
//! them. Runs from `adb shell` (see `scripts/mediacodec_check.sh`).

#[cfg(not(all(target_os = "android", feature = "mediacodec", feature = "native")))]
fn main() {
    eprintln!("mediacodec-check needs Android and the mediacodec + native features");
    std::process::exit(2);
}

#[cfg(all(target_os = "android", feature = "mediacodec", feature = "native"))]
fn main() {
    use alhazen_core::Source;
    use alhazen_core::mediacodec::{MediaCodecVideoDecoder, is_software};
    use alhazen_core::backend::Registry;
    use alhazen_core::decode::{DecodedFrame, VideoDecoder, YuvPlanes};
    use alhazen_core::demux::StreamKind;
    use md5::{Digest, Md5};

    fn fail(why: impl std::fmt::Display) -> ! {
        println!("FAIL: {why}");
        std::process::exit(1);
    }

    let path = std::env::args().nth(1).expect("usage: mediacodec-check <file>");
    let source = Source::parse(&path).expect("source");
    let mut src = source.open().expect("open");
    let format = alhazen_core::demux::probe(src.as_mut()).expect("probe").expect("not a media file");
    let mut demuxer = Registry::empty_with_native().open_demuxer(&source, format, src, None).expect("demuxer");
    let stream = demuxer.streams().iter().find(|s| s.kind == StreamKind::Video).cloned().expect("no video");
    let prefs = alhazen_core::output::OutputPrefs { ten_bit: std::env::var_os("ALHAZEN_TEN_BIT").is_some(), ..Default::default() };
    let mut decoder = MediaCodecVideoDecoder::new(&stream, prefs).unwrap_or_else(|e| fail(e));
    let started = std::time::Instant::now();
    let mut count = 0usize;
    let mut print = |decoder: &mut MediaCodecVideoDecoder| {
        loop {
            let f = match decoder.receive_frame() {
                Ok(Some(DecodedFrame::Yuv(f))) => f,
                Ok(Some(_)) => continue,
                Ok(None) => return,
                Err(e) => fail(format!("at picture {count}: {e}")),
            };
            let mut md5 = Md5::new();
            match &f.planes {
                YuvPlanes::U8(planes) => planes.iter().for_each(|p| md5.update(p)),
                YuvPlanes::U16(planes) => planes.iter().flatten().for_each(|s| md5.update(s.to_le_bytes())),
            }
            let digest: String = md5.finalize().iter().map(|b| format!("{b:02x}")).collect();
            println!("{count} {}x{} {digest}", f.width, f.height);
            count += 1;
        }
    };
    while let Ok(Some(packet)) = demuxer.next_packet() {
        if packet.stream == stream.id {
            if let Err(e) = decoder.send_packet(&packet) {
                fail(e);
            }
            print(&mut decoder);
        }
    }
    decoder.send_eof();
    print(&mut decoder);
    let name = decoder.name().unwrap_or("(unnamed)".into());
    eprintln!("{count} pictures in {:?} by {name} ({})", started.elapsed(), if is_software(&name) { "software" } else { "hardware" });
}
