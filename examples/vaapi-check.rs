//! `vaapi-check <file>`: decodes a file's H.264, VP8 or VP9 through VA-API (an AMD or Intel GPU) and prints
//! each picture's MD5, as `ffmpeg -i <file> -f framemd5 -pix_fmt yuv420p -` would, so the two can
//! be compared line by line. Then a summary: pictures, time, the driver.
//! `ALHAZEN_TEN_BIT=1` keeps 10-bit pictures' samples, hashed as
//! `-pix_fmt yuv420p10le` hashes them.
//! `ALHAZEN_VAAPI_ANY_DRIVER=1` lets it run on NVIDIA's VA-API driver too.

#[cfg(not(all(target_os = "linux", feature = "vaapi", feature = "native")))]
fn main() {
    eprintln!("vaapi-check needs Linux and the vaapi + native features");
    std::process::exit(2);
}

#[cfg(all(target_os = "linux", feature = "vaapi", feature = "native"))]
fn main() {
    use alhazen_core::Source;
    use alhazen_core::backend::Registry;
    use alhazen_core::decode::{DecodedFrame, VideoDecoder, YuvPlanes};
    use alhazen_core::demux::StreamKind;
    use md5::{Digest, Md5};

    let path = std::env::args().nth(1).expect("usage: vaapi-check <file>");
    let source = Source::parse(&path).expect("source");
    let mut src = source.open().expect("open");
    let format = alhazen_core::demux::probe(src.as_mut()).expect("probe").expect("not a media file");
    let mut demuxer = Registry::empty_with_native().open_demuxer(&source, format, src, None).expect("demuxer");
    let stream = demuxer.streams().iter().find(|s| s.kind == StreamKind::Video).cloned().expect("no video");
    let prefs = alhazen_core::output::OutputPrefs { ten_bit: std::env::var_os("ALHAZEN_TEN_BIT").is_some(), ..Default::default() };
    let mut decoder = match alhazen_core::vaapi::VaapiVideoDecoder::new(&stream, prefs) {
        Ok(d) => d,
        Err(e) => {
            println!("FAIL: VA-API decoder: {e}");
            std::process::exit(1);
        }
    };
    let started = std::time::Instant::now();
    let mut count = 0usize;
    let mut print = |frame: DecodedFrame| {
        let DecodedFrame::Yuv(f) = frame else { return };
        let mut md5 = Md5::new();
        match &f.planes {
            YuvPlanes::U8(planes) => planes.iter().for_each(|p| md5.update(p)),
            YuvPlanes::U16(planes) => planes.iter().flatten().for_each(|s| md5.update(s.to_le_bytes())),
        }
        let digest: String = md5.finalize().iter().map(|b| format!("{b:02x}")).collect();
        println!("{count} {}x{} {digest}", f.width, f.height);
        count += 1;
    };
    while let Ok(Some(packet)) = demuxer.next_packet() {
        if packet.stream != stream.id {
            continue;
        }
        if let Err(e) = decoder.send_packet(&packet) {
            println!("FAIL: at picture {count}: {e}");
            std::process::exit(1);
        }
        while let Ok(Some(frame)) = decoder.receive_frame() {
            print(frame);
        }
    }
    decoder.send_eof();
    while let Ok(Some(frame)) = decoder.receive_frame() {
        print(frame);
    }
    eprintln!("{count} pictures in {:?}", started.elapsed());
}
