//! NVIDIA's GPU decoders (NVDEC) on Linux. Each test prints a note and passes on machines without
//! NVDEC (CI); on an NVIDIA machine they all run.
#![cfg(all(target_os = "linux", feature = "nvdec", feature = "native"))]

use std::process::Command;
use std::time::Duration;

use alhazen_core::backend::Registry;
use alhazen_core::decode::{DecodedFrame, VideoDecoder, YuvFrame};
use alhazen_core::demux::{Demuxer, StreamInfo, StreamKind};
use alhazen_core::nvdec::NvdecVideoDecoder;
use alhazen_core::Source;

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn demuxer(name: &str) -> Box<dyn Demuxer> {
    let source = Source::parse(&fixture(name)).unwrap();
    let mut src = source.open().unwrap();
    let format = alhazen_core::demux::probe(src.as_mut()).unwrap().unwrap();
    Registry::empty_with_native().open_demuxer(&source, format, src, None).unwrap()
}

fn video(d: &dyn Demuxer) -> StreamInfo {
    d.streams().iter().find(|s| s.kind == StreamKind::Video).unwrap().clone()
}

fn gpu() -> bool {
    let ok = alhazen_core::nvdec::available();
    if !ok {
        eprintln!("skipped: no NVDEC on this machine");
    }
    ok
}

/// Every frame of `name` through NVDEC, with an optional output hint.
fn decode(name: &str, hint: Option<(u32, u32)>) -> Vec<YuvFrame> {
    let mut d = demuxer(name);
    let s = video(d.as_ref());
    let mut dec = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
    let mut frames = vec![];
    while let Some(p) = d.next_packet().unwrap() {
        if p.stream != s.id {
            continue;
        }
        dec.set_output_hint(hint);
        dec.send_packet(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
            frames.push(f);
        }
    }
    dec.send_eof();
    while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
        frames.push(f);
    }
    frames
}

fn check(name: &str, count: usize) {
    let frames = decode(name, None);
    let pts: Vec<Duration> = frames.iter().map(|f| f.pts).collect();
    assert_eq!(frames.len(), count, "{name}: frames");
    assert!(frames.iter().all(|f| (f.width, f.height) == (320, 240)), "{name}: size");
    assert_eq!(pts[0], Duration::ZERO, "{name}: first pts");
    assert!(pts.windows(2).all(|w| w[0] < w[1]), "{name}: presentation order");
}

#[test]
fn every_codec_decodes_every_frame() {
    if !gpu() {
        return;
    }
    check("h264_aac.mp4", 30);
    check("hevc.mkv", 30);
    check("hevc_10bit.mp4", 30);
    check("vp8.webm", 60);
    check("vp9_profile0.webm", 60);
    check("vp9_10bit.webm", 60);
    check("vp9.mp4", 60);
    check("av1.webm", 60);
    check("av1.mp4", 60);
}

/// ffmpeg's first frame as 8-bit planar 4:2:0, or `None` without ffmpeg.
fn ffmpeg_first_frame(name: &str) -> Option<Vec<u8>> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i", &fixture(name), "-frames:v", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"])
        .output()
        .ok()?;
    assert!(out.status.success(), "ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
    Some(out.stdout)
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mse = a.iter().zip(b).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum::<f64>() / a.len() as f64;
    if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
}

#[test]
fn pictures_match_ffmpeg() {
    if !gpu() {
        return;
    }
    for (name, min_db) in [
        ("h264_aac.mp4", 45.0),
        ("hevc.mkv", 45.0),
        ("vp8.webm", 45.0),
        ("vp9_profile0.webm", 45.0),
        ("av1.webm", 45.0),
        // 10-bit: we keep the high 8 bits, ffmpeg rounds/dithers; still visually identical.
        ("hevc_10bit.mp4", 35.0),
        ("vp9_10bit.webm", 35.0),
    ] {
        let f = &decode(name, None)[0];
        let ours: Vec<u8> = f.u8_planes().unwrap().concat();
        let Some(reference) = ffmpeg_first_frame(name) else {
            eprintln!("skipped comparison: no ffmpeg");
            return;
        };
        let db = psnr(&ours, &reference);
        eprintln!("{name}: {db:.1} dB");
        assert!(db >= min_db, "{name}: {db:.1} dB");
    }
}

#[test]
fn resolution_change_mid_stream() {
    if !gpu() {
        return;
    }
    let frames = decode("vp9_size_change.webm", None);
    let small = frames.iter().filter(|f| (f.width, f.height) == (320, 240)).count();
    let large = frames.iter().filter(|f| (f.width, f.height) == (640, 360)).count();
    assert_eq!((small, large), (30, 30));
    assert!(frames[..30].iter().all(|f| f.width == 320), "small frames first");
}

#[test]
fn dropping_mid_stream_then_decoding_again() {
    if !gpu() {
        return;
    }
    let mut d = demuxer("hevc.mkv");
    let s = video(d.as_ref());
    let mut dec = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
    for _ in 0..5 {
        let p = d.next_packet().unwrap().unwrap();
        dec.send_packet(&p).unwrap();
    }
    drop(dec);
    check("hevc.mkv", 30);
}

#[test]
fn two_decoders_on_two_threads() {
    if !gpu() {
        return;
    }
    let a = std::thread::spawn(|| decode("av1.webm", None));
    let b = std::thread::spawn(|| decode("h264_aac.mp4", None));
    let (a, b) = (a.join().unwrap(), b.join().unwrap());
    assert_eq!((a.len(), b.len()), (60, 30));
    // Each thread got its own pictures, intact (bit-exact vs ffmpeg for these 8-bit streams).
    for (name, frames) in [("av1.webm", &a), ("h264_aac.mp4", &b)] {
        let Some(reference) = ffmpeg_first_frame(name) else { return };
        assert_eq!(psnr(&frames[0].u8_planes().unwrap().concat(), &reference), f64::INFINITY, "{name}");
    }
}

#[test]
fn flush_then_restart_from_the_first_keyframe() {
    if !gpu() {
        return;
    }
    let mut d = demuxer("h264_aac.mp4");
    let s = video(d.as_ref());
    let mut dec = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
    let packets: Vec<_> = std::iter::from_fn(|| d.next_packet().unwrap()).filter(|p| p.stream == s.id).collect();
    for p in &packets[..10] {
        dec.send_packet(p).unwrap();
    }
    dec.flush();
    assert!(dec.receive_frame().unwrap().is_none(), "flush drops queued frames");
    let mut pts = vec![];
    for p in &packets {
        dec.send_packet(p).unwrap();
        while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
            pts.push(f.pts);
        }
    }
    dec.send_eof();
    while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
        pts.push(f.pts);
    }
    assert_eq!(pts.len(), 30);
    assert_eq!(pts[0], Duration::ZERO);
}

#[test]
fn streams_outside_the_gpus_size_limits_are_not_claimed() {
    if !gpu() {
        return;
    }
    use alhazen_core::backend::Backend;
    use alhazen_core::demux::Codec;
    let backend = alhazen_core::nvdec::NvdecBackend::new(true);
    let stream = |codec, w, h| {
        let mut s = StreamInfo::new(1, StreamKind::Video, codec);
        (s.width, s.height) = (w, h);
        s
    };
    assert!(backend.supports_video(&stream(Codec::Hevc, 1920, 1080)));
    assert!(!backend.supports_video(&stream(Codec::Hevc, 64, 64)), "below HEVC's 144x144 minimum");
    assert!(!backend.supports_video(&stream(Codec::H264, 8192, 8192)), "above H.264's 4096x4096 maximum");
    assert!(backend.supports_video(&stream(Codec::Av1, 0, 0)), "unknown size: let the decoder decide");
}

#[test]
fn output_hint_scales_on_the_gpu() {
    if !gpu() {
        return;
    }
    let frames = decode("av1.webm", Some((160, 160)));
    assert!(frames.iter().all(|f| (f.width, f.height) == (160, 120)), "{:?}", (frames[0].width, frames[0].height));
    let frames = decode("hevc_10bit.mp4", Some((4000, 4000)));
    assert!(frames.iter().all(|f| (f.width, f.height) == (320, 240)), "never enlarged");
}

#[test]
fn output_hint_changes_apply_at_the_next_keyframe_with_intact_pictures() {
    if !gpu() {
        return;
    }
    // Changing NVDEC's output size mid-GOP (cuvidReconfigureDecoder outside a sequence callback)
    // corrupted H.264 pictures (all zeros: a green screen while resizing the window). Changes now
    // wait for a keyframe; until then the pipeline's CPU scaler sizes the frames.
    // (file, full width, keyframes, packet the window shrinks at, packet it grows back at)
    for (name, full, keys, shrink, grow) in [("av1.webm", 320, [0, 30, 60], 10, 40), ("h264_aac.ts", 320, [0, 25, 50], 10, 40)] {
        let mut d = demuxer(name);
        let s = video(d.as_ref());
        let mut dec = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
        let mut frames = vec![];
        let mut sent = 0;
        while let Some(p) = d.next_packet().unwrap() {
            if p.stream != s.id {
                continue;
            }
            if sent == shrink {
                dec.set_output_hint(Some((160, 160)));
            } else if sent == grow {
                dec.set_output_hint(None);
            }
            dec.send_packet(&p).unwrap();
            sent += 1;
            while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
                frames.push(f);
            }
        }
        dec.send_eof();
        while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
            frames.push(f);
        }
        let widths: Vec<u32> = frames.iter().map(|f| f.width).collect();
        eprintln!("{name}: {widths:?}");
        let next_key = |at: usize| keys.into_iter().find(|&k| k >= at).unwrap_or(frames.len());
        let (small_from, full_from) = (next_key(shrink), next_key(grow));
        for (i, &w) in widths.iter().enumerate() {
            let expected = if i >= small_from && i < full_from { 160 } else { full };
            assert_eq!(w, expected, "{name} frame {i}: {widths:?}");
        }
        for (i, f) in frames.iter().enumerate().step_by(3) {
            let Some(reference) = ffmpeg_frame(name, i, (f.width, f.height)) else { return };
            let db = psnr(&f.u8_planes().unwrap().concat(), &reference);
            assert!(db >= 25.0, "{name} frame {i} at {}x{}: {db:.1} dB (corrupt?)", f.width, f.height);
        }
    }
}

/// ffmpeg's frame `index` scaled to `size`, 8-bit planar 4:2:0, or `None` without ffmpeg.
fn ffmpeg_frame(name: &str, index: usize, size: (u32, u32)) -> Option<Vec<u8>> {
    let filter = format!("select=eq(n\\,{index}),scale={}:{}", size.0, size.1);
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i", &fixture(name), "-vf", &filter, "-frames:v", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"])
        .output()
        .ok()?;
    assert!(out.status.success(), "ffmpeg: {}", String::from_utf8_lossy(&out.stderr));
    Some(out.stdout)
}

#[test]
fn a_hint_below_the_gpus_minimum_still_decodes() {
    if !gpu() {
        return;
    }
    // A thumbnail-sized view: HEVC's decoder minimum is 144x144, VP9/AV1's 128x128.
    for name in ["hevc.mkv", "av1.webm", "h264_aac.mp4"] {
        let frames = decode(name, Some((64, 36)));
        assert!(!frames.is_empty(), "{name}: no frames");
        assert!(frames.iter().all(|f| f.width <= 320 && f.height <= 240), "{name}: never enlarged");
    }
}

use alhazen_core::audio::AudioOutputConfig;
use alhazen_core::{FfmpegConfig, Player, PlayerConfig};

fn player(name: &str, prefer_hardware: bool) -> Player {
    let config = PlayerConfig {
        audio_output: AudioOutputConfig::Disabled,
        ffmpeg: FfmpegConfig { enabled: false, ..Default::default() },
        prefer_hardware,
        ..Default::default()
    };
    Player::open(Source::parse(&fixture(name)).unwrap(), config).unwrap()
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_player_decodes_on_the_gpu_by_default() {
    if !gpu() {
        return;
    }
    for name in ["h264_aac.mp4", "vp9_profile0.webm", "av1.webm"] {
        let p = player(name, true);
        assert_eq!(p.stats().video_backend, Some("nvdec"), "{name}");
        p.play();
        wait("a frame", || p.current_frame().is_some());
    }
}

#[test]
fn without_prefer_hardware_vp9_and_av1_stay_native() {
    if !gpu() {
        return;
    }
    assert_eq!(player("vp9_profile0.webm", false).stats().video_backend, Some("native"));
    assert_eq!(player("av1.webm", false).stats().video_backend, Some("native"));
    assert_eq!(player("h264_aac.mp4", false).stats().video_backend, Some("nvdec"), "no native H.264");
}

#[test]
fn seeking_restarts_at_the_target() {
    if !gpu() {
        return;
    }
    let p = player("h264_aac.mp4", true);
    wait("first frame", || p.current_frame().is_some());
    for target in [700u64, 200, 500] {
        let t = Duration::from_millis(target);
        p.seek(t);
        wait("frame at target", || p.current_frame().is_some_and(|f| f.pts() <= t && f.pts() + Duration::from_millis(34) > t));
    }
}

/// Variants NVDEC can't decode (here: 10-bit H.264, 4:4:4 HEVC and VP9) must still play, through
/// the next backend that can: a regression found in review (they showed no picture at all).
#[test]
fn variants_the_gpu_cannot_decode_still_play() {
    if !gpu() {
        return;
    }
    let ffmpeg = Command::new("ffmpeg").arg("-version").output().is_ok();
    for name in ["h264_10bit.mkv", "hevc_444.mkv", "vp9_444.webm"] {
        if !ffmpeg && name != "vp9_444.webm" {
            eprintln!("skipped {name}: needs ffmpeg");
            continue;
        }
        let config = PlayerConfig { audio_output: AudioOutputConfig::Disabled, ..Default::default() };
        let p = Player::open(Source::parse(&fixture(name)).unwrap(), config).unwrap();
        p.play();
        let start = std::time::Instant::now();
        let mut shown = std::collections::BTreeSet::new();
        while start.elapsed() < Duration::from_secs(5) && shown.len() < 20 {
            if let Some(f) = p.current_frame() {
                shown.insert(f.pts());
            }
            assert!(!p.state().is_error(), "{name}: {:?}", p.state());
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!("{name}: {} frames via {:?}", shown.len(), p.stats().video_backend);
        assert!(shown.len() >= 20, "{name}: only {} frames shown", shown.len());
        assert_ne!(p.stats().video_backend, Some("nvdec"), "{name}");
    }
}

#[test]
fn variants_known_from_setup_data_are_not_offered_to_the_gpu() {
    if !gpu() {
        return;
    }
    use alhazen_core::backend::Backend;
    let backend = alhazen_core::nvdec::NvdecBackend::new(true);
    for (name, claimed) in [("h264_aac.mp4", true), ("hevc_10bit.mp4", true), ("h264_10bit.mkv", false), ("hevc_444.mkv", false)] {
        let d = demuxer(name);
        assert_eq!(backend.supports_video(&video(d.as_ref())), claimed, "{name}");
    }
}

/// The middle part is wider than the GPU decodes: creating the decoder for it fails. Decoding
/// must resume once the stream is decodable again (the pipeline flushes and waits for a keyframe
/// after an error, as here).
#[test]
fn recovers_after_a_part_the_gpu_cannot_decode() {
    if !gpu() {
        return;
    }
    let mut d = demuxer("vp9_too_wide.webm");
    let s = video(d.as_ref());
    let mut dec = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
    let (mut frames, mut errors, mut skip_to_keyframe) = (vec![], 0, false);
    while let Some(p) = d.next_packet().unwrap() {
        if p.stream != s.id || (skip_to_keyframe && !p.keyframe) {
            continue;
        }
        skip_to_keyframe = false;
        if dec.send_packet(&p).is_err() {
            errors += 1;
            dec.flush();
            skip_to_keyframe = true;
            continue;
        }
        while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
            frames.push(f.pts);
        }
    }
    dec.send_eof();
    while let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
        frames.push(f.pts);
    }
    let after = frames.iter().filter(|p| **p >= Duration::from_millis(1000)).count();
    eprintln!("{} frames, {errors} errors, {after} after the wide part", frames.len());
    assert!(errors > 0, "the wide part can't be decoded");
    assert_eq!(after, 15, "decoding resumes when the stream is decodable again");
}

/// Frames keep their packets' timestamps exactly (no rounding through NVDEC's clock).
#[test]
fn timestamps_round_trip_exactly() {
    if !gpu() {
        return;
    }
    for name in ["h264_aac.mp4", "av1.webm", "hevc.mkv"] {
        let mut d = demuxer(name);
        let s = video(d.as_ref());
        let packets: std::collections::BTreeSet<Duration> =
            std::iter::from_fn(|| d.next_packet().unwrap()).filter(|p| p.stream == s.id).map(|p| p.pts).collect();
        let frames = decode(name, None);
        let odd: Vec<_> = frames.iter().map(|f| f.pts).filter(|p| !packets.contains(p)).take(3).collect();
        assert!(odd.is_empty(), "{name}: frame timestamps not from any packet: {odd:?}");
    }
}


/// ffmpeg's first frame as 16-bit little-endian planar 4:2:0, or `None` without ffmpeg.
fn ffmpeg_10bit(name: &str) -> Option<Vec<u16>> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i", &fixture(name), "-frames:v", "1", "-pix_fmt", "yuv420p10le", "-f", "rawvideo", "-"])
        .output()
        .ok()?;
    out.status.success().then(|| out.stdout.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect())
}

#[test]
fn hevc_10bit_planes_match_ffmpeg_exactly() {
    if !gpu() {
        return;
    }
    let mut d = demuxer("hdr_pq.mkv");
    let s = video(d.as_ref());
    let prefs = alhazen_core::OutputPrefs { ten_bit: true, ..Default::default() };
    let mut dec = NvdecVideoDecoder::new(&s, prefs).unwrap();
    let frame = loop {
        let p = d.next_packet().unwrap().expect("a frame before the end");
        if p.stream != s.id {
            continue;
        }
        dec.send_packet(&p).unwrap();
        if let Some(DecodedFrame::Yuv(f)) = dec.receive_frame().unwrap() {
            break f;
        }
    };
    assert_eq!(frame.bit_depth, 10);
    let alhazen_core::decode::YuvPlanes::U16(p) = &frame.planes else { panic!("expected 16-bit planes") };
    let Some(reference) = ffmpeg_10bit("hdr_pq.mkv") else { return eprintln!("no ffmpeg") };
    let packed: Vec<u16> = p.iter().flatten().copied().collect();
    assert_eq!(packed.len(), reference.len());
    assert!(packed == reference, "NVDEC 10-bit samples differ from ffmpeg's");
}

// GPU conversion (`OutputPrefs::gpu_bgra`): the CUDA kernel against the CPU path.

use alhazen_core::color::StreamColor;
use alhazen_core::convert::frame_to_bgra;
use alhazen_core::scale::fit_within;

/// The reference for the kernel's output: the CPU path's full-size BGRA (converted, tone mapped
/// when HDR), scaled to the hinted size in RGB. (The CPU path itself scales the Y, U and V planes
/// separately, which fringes colour at hard edges; the kernel scales after converting chroma
/// sample by sample, so that is not what it should match.)
fn cpu_bgra(f: &YuvFrame, hint: Option<(u32, u32)>) -> Vec<u8> {
    use fast_image_resize::images::{Image, ImageRef};
    use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
    let mut full = Vec::new();
    frame_to_bgra(f, &mut full).unwrap();
    let Some((w, h)) = hint.and_then(|h| fit_within(f.width, f.height, h)) else { return full };
    let src = ImageRef::new(f.width, f.height, &full, PixelType::U8x4).unwrap();
    let mut dst = Image::new(w, h, PixelType::U8x4);
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    Resizer::new().resize(&src, &mut dst, &options).unwrap();
    dst.into_vec()
}

/// The first frame of `name` through the kernel (with output hint `hint`) and through the CPU
/// path at the same size: their PSNR.
fn gpu_vs_cpu(name: &str, hint: Option<(u32, u32)>) -> f64 {
    let (mut d, s) = { let d = demuxer(name); let s = video(d.as_ref()); (d, s) };
    let gpu_prefs = alhazen_core::OutputPrefs { gpu_bgra: true, ten_bit: true, ..Default::default() };
    let cpu_prefs = alhazen_core::OutputPrefs { ten_bit: true, ..Default::default() };
    let mut gpu = NvdecVideoDecoder::new(&s, gpu_prefs).unwrap();
    let mut cpu = NvdecVideoDecoder::new(&s, cpu_prefs).unwrap();
    gpu.set_output_hint(hint);
    let (mut g, mut c) = (None, None);
    while g.is_none() || c.is_none() {
        let p = d.next_packet().unwrap().expect("frames before the end");
        if p.stream != s.id {
            continue;
        }
        gpu.send_packet(&p).unwrap();
        cpu.send_packet(&p).unwrap();
        if g.is_none() {
            g = gpu.receive_frame().unwrap();
        }
        if c.is_none() {
            c = cpu.receive_frame().unwrap();
        }
    }
    let Some(DecodedFrame::Bgra { width, height, bgra, .. }) = g else { panic!("{name}: the GPU path gave no BGRA frame") };
    let Some(DecodedFrame::Yuv(mut y)) = c else { panic!("{name}: the CPU path gave no YUV frame") };
    y.color.apply_stream(&StreamColor::of(&s));
    let want = hint.and_then(|h| fit_within(y.width, y.height, h)).unwrap_or((y.width, y.height));
    assert_eq!((width, height), want, "{name}: output size");
    let reference = cpu_bgra(&y, hint);
    let db = psnr(&bgra, &reference);
    eprintln!("{name} at {want:?}: {db:.1} dB");
    db
}

#[test]
fn sdr_kernel_matches_cpu() {
    if gpu() {
        assert!(gpu_vs_cpu("h264_aac.mp4", None) >= 45.0);
    }
}

#[test]
fn hdr_kernel_matches_cpu_tone_mapping() {
    if gpu() {
        assert!(gpu_vs_cpu("hdr_pq.mkv", None) >= 40.0);
    }
}

#[test]
fn scaled_kernel_close_to_cpu() {
    if gpu() {
        assert!(gpu_vs_cpu("h264_aac.mp4", Some((160, 90))) >= 35.0);
    }
}

#[test]
fn odd_sizes_match_cpu() {
    if gpu() {
        assert!(gpu_vs_cpu("h264_aac.mp4", Some((159, 89))) >= 35.0);
    }
}

#[test]
fn kernel_scales_to_a_new_size_on_any_frame() {
    if !gpu() {
        return;
    }
    let mut d = demuxer("h264_aac.mp4");
    let s = video(d.as_ref());
    let mut gpu = NvdecVideoDecoder::new(&s, alhazen_core::OutputPrefs { gpu_bgra: true, ..Default::default() }).unwrap();
    let mut cpu = NvdecVideoDecoder::new(&s, Default::default()).unwrap();
    let sizes = [None, Some((200, 112)), Some((120, 68))];
    let (mut packets, mut checked) = (0usize, 0);
    while let Some(p) = d.next_packet().unwrap() {
        if p.stream != s.id {
            continue;
        }
        let hint = sizes[(packets / 5).min(2)]; // changes at packets 5 and 10, which are not keyframes
        assert!(packets % 5 != 0 || packets == 0 || !p.keyframe, "the fixture's GOP must not line up with the changes");
        gpu.set_output_hint(hint);
        gpu.send_packet(&p).unwrap();
        cpu.send_packet(&p).unwrap();
        packets += 1;
        while let (Some(DecodedFrame::Bgra { width, height, bgra, .. }), Some(DecodedFrame::Yuv(y))) =
            (gpu.receive_frame().unwrap(), cpu.receive_frame().unwrap())
        {
            let want = hint.and_then(|h| fit_within(y.width, y.height, h)).unwrap_or((y.width, y.height));
            assert_eq!((width, height), want, "frame after packet {packets}");
            let db = psnr(&bgra, &cpu_bgra(&y, hint));
            assert!(db >= 35.0, "packet {packets}: {db:.1} dB at {want:?}");
            checked += 1;
        }
        if packets == 14 {
            break;
        }
    }
    assert!(checked >= 8, "{checked} frames checked");
}

#[test]
fn the_player_converts_on_the_gpu() {
    if !gpu() {
        return;
    }
    let config = alhazen_core::PlayerConfig {
        clock: Some(std::sync::Arc::new(alhazen_core::clock::MockClock::new())),
        audio_output: alhazen_core::audio::AudioOutputConfig::Disabled,
        backend_order: Some(vec!["nvdec"]),
        ..Default::default()
    };
    let player = alhazen_core::Player::open(Source::parse(&fixture("hdr_pq.mkv")).unwrap(), config).unwrap();
    let start = std::time::Instant::now();
    let frame = loop {
        if let Some(f) = player.current_frame() {
            break f;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no frame");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(matches!(frame, alhazen_core::VideoFrame::Bgra { .. }));
    let stats = player.stats();
    assert_eq!((stats.video_backend, stats.conversion, stats.hdr), (Some("nvdec"), "gpu", alhazen_core::Transfer::Pq));
}

/// `name`'s pictures as DMA-BUF (`OutputPrefs::dmabuf`), each mapped and unpacked to I420, while
/// the last six are held as a renderer would. Empty when CUDA can't export DMA-BUF here.
fn decode_dmabuf(name: &str) -> Vec<(u32, u32, Vec<u8>)> {
    use std::os::fd::AsRawFd;
    let mut d = demuxer(name);
    let s = video(d.as_ref());
    let prefs = alhazen_core::OutputPrefs { dmabuf: true, ..Default::default() };
    let mut dec = NvdecVideoDecoder::new(&s, prefs).unwrap();
    let (mut out, mut held) = (vec![], std::collections::VecDeque::new());
    let mut take = |frame: DecodedFrame| {
        let DecodedFrame::DmaBuf(f) = frame else { return false };
        let o = &f.objects()[0];
        assert_eq!(o.modifier, 0, "linear");
        // SAFETY: a read-only shared mapping of the whole object, unmapped below.
        let map = unsafe { libc::mmap(std::ptr::null_mut(), o.size as usize, libc::PROT_READ, libc::MAP_SHARED, o.fd().as_raw_fd(), 0) };
        if map == libc::MAP_FAILED {
            // CUDA device memory exported as DMA-BUF needn't be mappable by the CPU.
            eprintln!("{name}: DMA-BUF exported but not mappable here ({}): pixels not compared", std::io::Error::last_os_error());
            return false;
        }
        let bytes = unsafe { std::slice::from_raw_parts(map.cast::<u8>(), o.size as usize) };
        let (w, h) = (f.width() as usize, f.height() as usize);
        let (y, uv) = (f.planes()[0], f.planes()[1]);
        let mut i420 = Vec::new();
        for row in 0..h {
            let at = y.offset as usize + row * y.pitch as usize;
            i420.extend_from_slice(&bytes[at..at + w]);
        }
        for half in 0..2 {
            for row in 0..h.div_ceil(2) {
                let at = uv.offset as usize + row * uv.pitch as usize;
                i420.extend(bytes[at..at + w.div_ceil(2) * 2].iter().skip(half).step_by(2));
            }
        }
        unsafe { libc::munmap(map, o.size as usize) };
        out.push((f.width(), f.height(), i420));
        held.push_back(f);
        if held.len() > 6 {
            held.pop_front();
        }
        true
    };
    while let Some(p) = d.next_packet().unwrap() {
        if p.stream != s.id {
            continue;
        }
        dec.send_packet(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        while let Some(f) = dec.receive_frame().unwrap() {
            if !take(f) {
                return vec![]; // copied out (no DMA-BUF export here), or not mappable
            }
        }
    }
    dec.send_eof();
    while let Some(f) = dec.receive_frame().unwrap() {
        take(f);
    }
    out
}

#[test]
fn dmabuf_pictures_match_the_copied_ones() {
    if !gpu() {
        return;
    }
    for name in ["h264_aac.mp4", "hevc.mkv"] {
        let exported = decode_dmabuf(name);
        if exported.is_empty() {
            eprintln!("skipped: CUDA can't export DMA-BUF on this machine, or its export can't be mapped");
            return;
        }
        let copied = decode(name, None);
        assert_eq!(exported.len(), copied.len(), "{name}: frames");
        for (i, ((w, h, i420), f)) in exported.iter().zip(&copied).enumerate() {
            assert_eq!((*w, *h), (f.width, f.height), "{name} frame {i}: size");
            let alhazen_core::decode::YuvPlanes::U8(planes) = &f.planes else { panic!("8-bit") };
            assert!(*i420 == planes.concat(), "{name} frame {i}: pixels differ from the copied picture");
        }
    }
}
