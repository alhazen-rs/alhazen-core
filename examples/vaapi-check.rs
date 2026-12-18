//! `vaapi-check <file>`: decodes a file's H.264, VP8 or VP9 through VA-API (an AMD or Intel GPU) and prints
//! each picture's MD5, as `ffmpeg -i <file> -f framemd5 -pix_fmt yuv420p -` would, so the two can
//! be compared line by line. Then a summary: pictures, time, the driver.
//! `ALHAZEN_TEN_BIT=1` keeps 10-bit pictures' samples, hashed as
//! `-pix_fmt yuv420p10le` hashes them.
//! `ALHAZEN_VAAPI_ANY_DRIVER=1` lets it run on NVIDIA's VA-API driver too.
//! `ALHAZEN_DMABUF=1` asks for DMA-BUF pictures (`FrameFormat::DmaBuf`), holding the last six as
//! a renderer would; linear ones are mapped and hashed the same way, tiled ones only described.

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
    let ten_bit = std::env::var_os("ALHAZEN_TEN_BIT").is_some();
    let dmabuf = std::env::var_os("ALHAZEN_DMABUF").is_some();
    let prefs = alhazen_core::output::OutputPrefs { ten_bit, dmabuf, ..Default::default() };
    let mut held = std::collections::VecDeque::new();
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
        let f = match frame {
            DecodedFrame::Yuv(f) => f,
            DecodedFrame::DmaBuf(d) => {
                let (w, h) = (d.width(), d.height());
                let format = String::from_utf8_lossy(&d.drm_format().to_le_bytes()).into_owned();
                match dmabuf_md5(&d, ten_bit) {
                    Some(digest) => println!("{count} {w}x{h} {digest} dmabuf {format}"),
                    None => println!("{count} {w}x{h} tiled dmabuf {format} modifier {:#x} planes {:?}", d.objects()[0].modifier, d.planes()),
                }
                count += 1;
                held.push_back(d);
                if held.len() > 6 {
                    held.pop_front();
                }
                return;
            }
            _ => return,
        };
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

/// A linear NV12/P010 DMA-BUF picture hashed as I420 (as `print` hashes copied pictures), or
/// `None` when its memory is tiled.
#[cfg(all(target_os = "linux", feature = "vaapi", feature = "native"))]
fn dmabuf_md5(d: &alhazen_core::DmaBufFrame, ten_bit: bool) -> Option<String> {
    use md5::{Digest, Md5};
    use std::os::fd::AsRawFd;
    if d.objects().iter().any(|o| o.modifier != 0) {
        return None;
    }
    let deep = d.drm_format() == alhazen_core::dmabuf::fourcc::P010;
    let maps: Vec<&[u8]> = d
        .objects()
        .iter()
        .map(|o| {
            let fd = o.fd().as_raw_fd();
            // SAFETY: a read-only shared mapping of the whole object, unmapped never (a short-lived tool).
            let len = if o.size > 0 { o.size as usize } else { unsafe { libc::lseek(fd, 0, libc::SEEK_END) as usize } };
            let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd, 0) };
            assert_ne!(p, libc::MAP_FAILED, "mmap of a DMA-BUF");
            unsafe { std::slice::from_raw_parts(p.cast::<u8>(), len) }
        })
        .collect();
    let (w, h) = (d.width() as usize, d.height() as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (y, uv) = (d.planes()[0], d.planes()[1]);
    let bytes = if deep { 2 } else { 1 };
    let mut md5 = Md5::new();
    let mut put = |b: &[u8]| {
        if !deep {
            md5.update(b);
        } else if ten_bit {
            b.chunks(2).for_each(|s| md5.update((u16::from_le_bytes([s[0], s[1]]) >> 6).to_le_bytes()));
        } else {
            b.chunks(2).for_each(|s| md5.update([s[1]]));
        }
    };
    for row in 0..h {
        let at = y.offset as usize + row * y.pitch as usize;
        put(&maps[y.object][at..at + w * bytes]);
    }
    for half in 0..2 {
        for row in 0..ch {
            let at = uv.offset as usize + row * uv.pitch as usize;
            let line = &maps[uv.object][at..at + cw * 2 * bytes];
            let samples: Vec<u8> = line.chunks(2 * bytes).flat_map(|pair| pair[half * bytes..(half + 1) * bytes].to_vec()).collect();
            put(&samples);
        }
    }
    Some(md5.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
