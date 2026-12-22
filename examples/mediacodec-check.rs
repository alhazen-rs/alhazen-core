//! `mediacodec-check <file>`: decodes a file's video with the phone's own decoder (MediaCodec) and
//! prints each picture's MD5, as `ffmpeg -i <file> -f framemd5 -pix_fmt yuv420p -` would, so the
//! two can be compared line by line. Then a summary: pictures, time, the decoder.
//! `ALHAZEN_TEN_BIT=1` keeps 10-bit pictures' samples, hashed as `-pix_fmt yuv420p10le` hashes
//! them; `ALHAZEN_RAW=file` also writes 8-bit pictures there. Runs from `adb shell` (see `scripts/mediacodec_check.sh`).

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

    // The library's log, with ALHAZEN_LOG=1.
    struct Stderr;
    impl log::Log for Stderr {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            eprintln!("{}: {}", r.level(), r.args());
        }
        fn flush(&self) {}
    }
    if std::env::var_os("ALHAZEN_LOG").is_some() {
        let _ = log::set_logger(&Stderr);
        log::set_max_level(log::LevelFilter::Debug);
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
    let mut raw = std::env::var_os("ALHAZEN_RAW").map(|p| std::fs::File::create(p).expect("ALHAZEN_RAW"));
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
            if let (Some(raw), YuvPlanes::U8(planes)) = (&mut raw, &f.planes) {
                planes.iter().for_each(|p| std::io::Write::write_all(raw, p).expect("write"));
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
