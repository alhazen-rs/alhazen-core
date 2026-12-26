# Test fixtures

## Text-only MP4

`text_tracks.mp4` is a synthetic ISO-BMFF file assembled from boxes without a codec
or external muxer. The two `trak` boxes have IDs 42 and 7 in that order. Each contains
one `tx3g` sample ("First" or "Second") followed by an empty sample, each lasting 1000
ticks at 1000 ticks per second. It contains no audio or video.

## How the audio and video fixtures were generated

Requires ffmpeg with `libsvtav1` and `libopus`.

```bash
export SVT_LOG=1
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 av1.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -movflags +faststart av1.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -c:a libopus -b:a 32k av1_with_audio.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -cluster_time_limit 250 av1_small_clusters.webm
head -c 20000 av1.webm > truncated.webm
# Phase 2 (audio):
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -c:a libvorbis -q:a 2 av1_vorbis.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 2 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -c:a aac -b:a 64k -movflags +faststart av1_aac.mp4
ffmpeg -v error -y -f lavfi -i sine=frequency=440:sample_rate=48000 -t 2 -c:a libopus -b:a 32k opus_only.webm
ffmpeg -v error -y -f lavfi -i sine=frequency=440:sample_rate=44100 -t 2 -c:a aac -b:a 64k -movflags +faststart aac_only.m4a
ffmpeg -v error -y -f lavfi -i sine=frequency=440:sample_rate=48000 -t 2 -af "pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0" -c:a libopus -b:a 96k opus_51.webm
ffmpeg -v error -y -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 1 -af "pan=5.1|FL=0*c0|FR=0*c0|FC=c0|LFE=0*c0|BL=0*c0|BR=0*c0" -c:a libvorbis -q:a 3 vorbis_51_center.webm
head -c 4096 /dev/urandom > not_video.bin
```

## Expected properties (the tests rely on these)

- 320×240, 60 frames at 30 fps, duration 2.000 s
- Keyframes at 0 ms and 1000 ms
- WebM files contain Cues
- `av1_with_audio.webm` has an Opus audio track
- `av1_small_clusters.webm` has clusters every ~267 ms that do not line up with keyframes (the 1000 ms keyframe sits inside the cluster starting at 800 ms)
- `truncated.webm` is the first 20000 bytes of `av1.webm`
- Audio fixtures: a 440 Hz sine, 2 s (`vorbis_51_center.webm`: 1 s, tone on the centre channel only)
- `av1_with_audio.webm`: Opus mono 48 kHz; `av1_vorbis.webm`: Vorbis mono 44.1 kHz; `av1_aac.mp4` / `aac_only.m4a`: AAC-LC mono 44.1 kHz
- `opus_51.webm`: 6-channel (multistream) Opus; `opus_51_center.webm`: 1 s, tone on the centre only
- ffmpeg writes `FlagDefault = 0` on audio tracks

## Timing fixtures

```bash
ffmpeg -v error -y -f lavfi -t 2 -i 'aevalsrc=0.2*sin(2*PI*(100+400*t)*t):s=48000:d=2' -t 2 -c:a libopus -b:a 96k chirp_opus.webm
ffmpeg -v error -y -f lavfi -t 2 -i 'aevalsrc=0.2*sin(2*PI*(100+400*t)*t):s=44100:d=2' -t 2 -c:a libvorbis -q:a 6 chirp_vorbis.webm
ffmpeg -v error -y -f lavfi -t 2 -i testsrc2=size=320x240:rate=30 -f lavfi -t 1 -i sine=frequency=440:sample_rate=48000 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -c:a libopus -b:a 32k av1_short_audio.webm
```

- `chirp_*.webm`: reference timestamps come from ffmpeg's decoder
  (`ffprobe -select_streams a:0 -show_entries frame=pts_time,nb_samples`): Opus 0.000/648, 0.014/960, 0.034/960, 0.054/960;
  Vorbis 0.000/576, 0.013/1024, 0.036/1024, 0.060/1024 (presentation time = Matroska block time − CodecDelay)
- `av1_short_audio.webm`: 2 s of video but only 1 s of audio
- `av1_6s_short_audio.webm`: 6 s of video but only 1 s of audio, more video than the player's
  packet queue holds (from PR #8 by yukimemi):

  ```sh
  ffmpeg -v error -y -f lavfi -t 6 -i testsrc2=size=128x72:rate=30 -f lavfi -t 1 -i sine=frequency=440:sample_rate=48000 -pix_fmt yuv420p -c:v libsvtav1 -preset 10 -g 30 -crf 45 -c:a libopus -b:a 32k av1_6s_short_audio.webm
  ```
- Note for zsh: write filter strings literally (or `${VAR}`); `$VAR:s…` is a zsh modifier

## Lacing fixtures

```bash
ffmpeg -v error -y -f lavfi -t 2 -i 'sine=frequency=440:sample_rate=44100' -t 2 -c:a libvorbis -q:a 2 vorbis_only.webm
python3 make_laced.py vorbis_only.webm laced_vorbis.webm
```

- `laced_vorbis.webm`: every 3 Vorbis frames Xiph-laced into one SimpleBlock (29 laced blocks), no
  DefaultDuration (frames in a block share its timestamp), unknown-size Segment, no Cues. mkvmerge
  laces Vorbis this way; `make_laced.py` reproduces it without mkvtoolnix. ffmpeg demuxes it back
  into the same 88 packets as `vorbis_only.webm`.


## Phase 3 fixtures (VP9, VP8, ProRes; ffmpeg-only codecs)

Requires ffmpeg with `libvpx`, `libx264` and `libx265`. Run with bash (zsh does not word-split `$V`).

```bash
V="-f lavfi -i testsrc2=size=320x240:rate=30"
ffmpeg -v error -y $V -t 2 -pix_fmt yuv420p -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 30 -crf 50 -b:v 0 vp9_profile0.webm
ffmpeg -v error -y $V -t 2 -pix_fmt yuv420p10le -profile:v 2 -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 30 -crf 50 -b:v 0 vp9_10bit.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=1024x576:rate=30 -t 0.34 -pix_fmt yuv420p -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -tile-columns 2 -crf 55 -b:v 0 vp9_tiles4.webm
ffmpeg -v error -y $V -t 2 -pix_fmt yuv420p -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 30 -crf 50 -b:v 0 -movflags +faststart vp9.mp4
ffmpeg -v error -y $V -t 2 -pix_fmt yuv420p -c:v libvpx -deadline realtime -cpu-used 8 -g 30 -crf 50 -b:v 200k vp8.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=192x128:rate=30 -t 0.2 -c:v prores_ks -profile:v 3 -pix_fmt yuv422p10le prores_hq.mov
ffmpeg -v error -y -f lavfi -i testsrc2=size=192x128:rate=30 -t 0.2 -c:v prores_ks -profile:v 4 -pix_fmt yuv444p10le prores_4444.mov
ffmpeg -v error -y -f lavfi -i testsrc2=size=192x128:rate=30 -t 0.1 -vf setfield=tff -c:v prores_ks -profile:v 4 -pix_fmt yuv444p10le -flags +ildct+ilme prores_4444_interlaced.mov
ffmpeg -v error -y -f lavfi -i testsrc2=size=192x120:rate=30 -t 0.2 -c:v prores_ks -profile:v 4 -pix_fmt yuv444p10le prores_4444_h120.mov
ffmpeg -v error -y -f lavfi -i testsrc2=size=192x120:rate=30 -t 0.1 -vf setfield=tff -c:v prores_ks -profile:v 4 -pix_fmt yuv444p10le -flags +ildct+ilme prores_4444_h120_interlaced.mov
ffmpeg -v error -y $V -t 2 -pix_fmt yuv420p -c:v libx265 -preset fast -crf 40 -x265-params log-level=none:keyint=30:min-keyint=30:open-gop=1:bframes=4 hevc_open_gop.mkv
ffmpeg -v error -y $V -f lavfi -i sine=frequency=440:sample_rate=44100 -t 1 -pix_fmt yuv420p -c:v libx264 -preset ultrafast -crf 40 -g 30 -c:a aac -b:a 48k -movflags +faststart h264_aac.mp4
ffmpeg -v error -y $V -t 1 -pix_fmt yuv420p -c:v libx265 -preset ultrafast -crf 40 -g 30 -x265-params log-level=none hevc.mkv
ffmpeg -v error -y -i vp9_tiles4.webm -c copy -f ivf ../../../vp9-mt/tests/data/tiles4.ivf
```

- VP9/VP8 fixtures: 320×240, 60 frames at 30 fps, keyframes at 0 and 1000 ms (`vp9_10bit.webm` is Profile 2)
- `vp9_tiles4.webm`: 1024×576, 11 frames, 4 tile columns on the key frame
- ProRes: 192×128, 6 frames (`prores_hq.mov` `apch` 4:2:2; `prores_4444*.mov` `ap4h` 4:4:4; the
  interlaced one is 3 frames, top field first)
- `prores_4444_h120*.mov`: 192×120, so the last macroblock row is partial (as at 1080p / 1080i)
- `h264_aac.mp4` (H.264 + AAC-LC 44.1 kHz) and `hevc.mkv`: 1 s, decodable only through ffmpeg
- `hevc_open_gop.mkv`: 2 s, open GOP (CRA keyframes at 0 and 1 s, 4 B-frames): decoding from the
  1 s keyframe makes ffmpeg skip the leading frames

## PCM fixtures

```bash
A="-f lavfi -i sine=frequency=440:sample_rate=48000 -t 0.25 -ac 2"
for spec in "pcm_s24le mov" "pcm_s24be mov" "pcm_s16le mov" "pcm_s16be mov" "pcm_f32le mov" "pcm_u8 mov" \
            "pcm_s16le mp4" "pcm_s16le mkv" "pcm_s24be mkv" "pcm_f32le mkv" "pcm_u8 mkv"; do
  set -- $spec; ffmpeg -v error -y $A -c:a $1 $1.$2
done
ffmpeg -v error -y -f lavfi -i testsrc2=size=128x96:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 0.4 -ac 2 -c:v prores_ks -profile:v 0 -pix_fmt yuv422p10le -c:a pcm_s24le prores_pcm.mov
```

- 0.25 s, 48 kHz stereo, 440 Hz at 1/8 amplitude spread at −3 dB (peak 0.0884)
- MOV sample entries: `in24` (with `wave/enda` = little endian for `pcm_s24le`, without for big
  endian), `sowt`, `twos`, `fl32` (+`enda`), `raw `; MP4 `ipcm` (+`pcmC`); Matroska `A_PCM/INT/LIT`,
  `A_PCM/INT/BIG`, `A_PCM/FLOAT/IEEE`, 8-bit unsigned `A_PCM/INT/LIT`
- `prores_pcm.mov`: ProRes Proxy video with 24-bit PCM audio, like camera/editor exports

## Colour-tagged fixtures

```bash
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 0.5 -pix_fmt yuv420p -c:v libx264 -preset ultrafast -crf 40 -colorspace bt709 -color_primaries bt709 -color_trc bt709 -color_range tv h264_bt709.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 0.2 -pix_fmt yuvj420p -c:v mjpeg -q:v 8 mjpeg_full_range.mkv
```

- `h264_bt709.mp4`: 320×240 tagged BT.709 (a height-based guess would say BT.601)
- `mjpeg_full_range.mkv`: full-range (JPEG) MJPEG; Matroska `Colour/Range` = 2

## Resolution change (NVDEC)

```bash
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x240:rate=30 -t 1 -pix_fmt yuv420p -c:v libvpx-vp9 -g 30 -deadline realtime -b:v 200k a.ivf
ffmpeg -v error -y -f lavfi -i testsrc2=size=640x360:rate=30 -t 1 -pix_fmt yuv420p -c:v libvpx-vp9 -g 30 -deadline realtime -b:v 300k b.ivf
printf "file 'a.ivf'\nfile 'b.ivf'\n" > list.txt
ffmpeg -v error -y -f concat -safe 0 -i list.txt -c copy vp9_size_change.webm
```

- `vp9_size_change.webm`: one VP9 track, 30 frames at 320×240 then 30 at 640×360 (a keyframe with
  the new size at 1 s).

## Stream variants GPUs often can't decode (NVDEC fallback)

```bash
S="-f lavfi -i testsrc2=size=320x240:rate=30 -t 1"
ffmpeg -v error -y $S -pix_fmt yuv420p10le -c:v libx264 -profile:v high10 -g 30 -crf 30 h264_10bit.mkv
ffmpeg -v error -y $S -pix_fmt yuv444p -c:v libx265 -x265-params log-level=error -g 30 -crf 30 hevc_444.mkv
ffmpeg -v error -y $S -pix_fmt yuv444p -c:v libvpx-vp9 -deadline realtime -g 30 -b:v 200k vp9_444.webm
```

- `h264_10bit.mkv`: H.264 High 10 ("Hi10P"); `hevc_444.mkv`: HEVC Range Extensions 4:4:4;
  `vp9_444.webm`: VP9 profile 1 (4:4:4). 30 frames each, 320×240.

## Too wide for the GPU, then back (NVDEC recovery)

```bash
for spec in "a 320x240" "b 8448x128" "c 320x240"; do n=${spec%% *}; sz=${spec##* }
  ffmpeg -v error -y -f lavfi -i testsrc2=size=$sz:rate=30 -t 0.5 -pix_fmt yuv420p -c:v libvpx-vp9 -deadline realtime -g 15 -b:v 200k $n.ivf
done
printf "file 'a.ivf'\nfile 'b.ivf'\nfile 'c.ivf'\n" > list.txt
ffmpeg -v error -y -f concat -safe 0 -i list.txt -c copy vp9_too_wide.webm
```

- `vp9_too_wide.webm`: 15 frames 320×240, 15 at 8448×128 (wider than NVDEC's 8192), 15 at 320×240.

## AAC 5.1 (channel order)

```bash
ffmpeg -v error -y -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 1 -af "pan=5.1|FL=0*c0|FR=0*c0|FC=c0|LFE=0*c0|BL=0*c0|BR=0*c0" -c:a aac -b:a 192k aac_51_center.mp4
```

- `aac_51_center.mp4`: AAC-LC 5.1, 1 s, the tone only on the centre channel.

## A/V content sync (flash and beep at 1.0 s)

```bash
ffmpeg -v error -y -f lavfi -i "color=c=black:s=320x240:r=30:d=2,drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='between(t,1,1.099)'" -f lavfi -i "aevalsrc='0.5*sin(2*PI*1000*t)*between(t,1,1.1)':s=48000:d=2" -c:v libvpx-vp9 -deadline realtime -g 30 -b:v 200k -c:a aac -b:a 96k -shortest sync.mp4
ffmpeg -v error -y -ss 0.5 -i sync.mp4 -c copy sync_cut.mp4
ffmpeg -v error -y -i sync.mp4 -c copy sync.mkv
ffmpeg -v error -y -i sync.mp4 -map 0:a -map 0:v -c copy audio_first.mp4
ffmpeg -v error -y -i h264_aac.mp4 -itsoffset 0.5 -i h264_aac.mp4 -map 0:v -map 1:a -c copy delayed_audio.mp4
```

- A white frame and a 1 kHz beep both start at 1.0 s. `sync.mp4`: audio edit list 1024 (AAC
  priming), video 0. `sync_cut.mp4`: a stream-copy cut at 0.5 s; both tracks' edit lists skip
  0.5 s (video 7680/15360, audio 24000/48000), so the flash and beep are at 0.5 s of playback.
  `sync.mkv`: AAC with Matroska CodecDelay. `audio_first.mp4`: `sync.mp4` with the audio as
  track 1 and the video as track 2, so at decode time 0 the audio packet comes before the keyframe. `delayed_audio.mp4`: the audio
  starts late through an empty edit (0.4768 s), as in screen recordings.

## Audio files (alhazen-core 0.5)

`bash make_audio_fixtures.sh` regenerates every fixture below. The signals are chirps, so a seek that lands on the wrong sample cannot line up by accident.

- `mp3_cbr.mp3` (CBR 96k, 44.1 kHz stereo, LAME/Info header), `mp3_vbr.mp3` (VBR, Xing TOC, 48 kHz), `mp3_mpeg2.mp3` (22.05 kHz mono), `mp3_mpeg25.mp3` (8 kHz mono), `mp3_no_xing.mp3` (no Xing/Info frame), `mp3_tagged.mp3` (ID3v2.3 with all test tags and a front-cover APIC of `cover.png`).
- `aac.aac` and `aac_tagged.aac` (ID3v2 before the ADTS frames): `aac_only.m4a` as ADTS.
- `flac.flac` and `flac_tagged.flac` (Vorbis comment and PICTURE block).
- `wav_s16.wav`, `wav_s24.wav` (WAVE_FORMAT_EXTENSIBLE), `wav_f32.wav`, `wav_u8.wav`, `wav_51.wav` (extensible, 6 channels), `wav_adpcm.wav` (IMA ADPCM, unsupported on purpose), `wav_tagged.wav` (LIST/INFO).
- `vorbis.ogg`, `opus.opus` (both tagged), `opus_51.opus`, `flac.oga` (FLAC in Ogg).
- `m4a_tagged.m4a` (iTunes `ilst` tags and `covr`), `mka_tagged.mka` (Matroska tags and a `cover.png` attachment).
- `cover.png`: 16×16 red; the cover in every tagged fixture.

## Decoder fallback

```bash
ffmpeg -v error -y -f lavfi -i "testsrc2=s=128x72:r=30:d=8" -f lavfi -i "sine=f=440:r=48000:d=8" -c:v libaom-av1 -cpu-used 8 -crf 50 -g 30 -c:a libopus -b:a 24k -shortest av1_8s_with_audio.webm
```

- `av1_8s_with_audio.webm`: long enough for a decoder that stalls once to stay behind the sound
  for longer than the fallback rule's 1.5 s (`tests/fallback.rs`).

## HLS and MPEG-TS

Made by [`hls/make_hls_fixtures.sh`](hls/make_hls_fixtures.sh) (ffmpeg with libx264, libx265;
packed audio is assembled by the script itself, as ffmpeg's HLS muxer writes TS instead).

- `h264_aac.ts`: H.264 320×180 + AAC mono, 1 s GOPs, 3 s (`.ts` files, `tests/ts.rs`).
- `hls/ts/`: TS VOD, 1 s segments, 6 s; also served as a sliding live window by the tests.
- `hls/fmp4/`: fragmented MP4 (CMAF) VOD, HEVC + AAC, `EXT-X-MAP`, 2 s segments.
- `hls/packed/`: packed audio (ADTS with an ID3 `PRIV` transportStreamTimestamp from 10 s).
- `hls/multi/`: master playlist, H.264 variants 640×360 and 320×180 without audio, AAC as a
  separate rendition (`EXT-X-MEDIA`); the tests serve the rendition from a second server.
- `hls/aes/`: AES-128 (`aes/key.bin`, fixed IV), 3 s.
- `hls/disc/`: three segments of `ts/`, `#EXT-X-DISCONTINUITY`, then a 160×90 encode whose clock
  starts over.
- `hls/wrap/`: TS VOD whose first video PTS is 8589816000 ticks (95442.4 s). The
  33-bit clock wraps about 1.32 s later. The first video PTS in `seg4.ts` is 241408.
- `long_gop.ts`: 160×90 H.264 with 10 s GOPs, 12 s (seeking must not scan the whole file).

## Apple decoders (5.1 Dolby)

```bash
for codec in ac3 eac3; do ffmpeg -v error -y -f lavfi -i "sine=f=220:d=2" -f lavfi -i "sine=f=330:d=2" -f lavfi -i "sine=f=440:d=2" -f lavfi -i "sine=f=60:d=2" -f lavfi -i "sine=f=550:d=2" -f lavfi -i "sine=f=660:d=2" -filter_complex "[0][1][2][3][4][5]join=inputs=6:channel_layout=5.1:map=0.0-FL|1.0-FR|2.0-FC|3.0-LFE|4.0-BL|5.0-BR" -c:a $codec -b:a 384k ${codec}_51.mkv; done
```

- `ac3_51.mkv`, `eac3_51.mkv`: 5.1 with a different tone on every channel (220, 330, 440, 60, 550, 660 Hz), so a decoder that outputs the channels in another order fails the comparison with ffmpeg (`tests/videotoolbox.rs`).

## HDR (10-bit PQ / HLG)

ffmpeg only writes container colour tags and HDR10 side data (Matroska `Colour`/`MasteringMetadata`, MP4 `colr`/`mdcv`/`clli`) when the frames carry them, so the HDR10 files take two passes: the first puts the SEI into the HEVC stream, the second decodes it (the SEI becomes frame side data) and re-encodes with `setparams`.

```bash
SRC="testsrc2=s=320x180:r=24:d=2"
PQ="setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv"
ffmpeg -y -f lavfi -i "$SRC" -pix_fmt yuv420p10le -c:v libx265 -x265-params "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400:hdr10=1" pass1.mkv
ffmpeg -y -i pass1.mkv -vf "$PQ" -pix_fmt yuv420p10le -c:v libx265 -x265-params "hdr10=1:repeat-headers=1" hdr_pq.mkv
ffmpeg -y -i hdr_pq.mkv -c copy hdr_pq.mp4
ffmpeg -y -f lavfi -i "$SRC" -vf "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc:range=tv" -pix_fmt yuv420p10le -c:v libx265 -x265-params "colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc" hdr_hlg.mkv
ffmpeg -y -f lavfi -i "$SRC" -pix_fmt yuv420p10le -c:v libx265 -x265-params "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc" -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc hdr_pq_nometa.mkv
ffmpeg -y -i pass1.mkv -vf "$PQ" -pix_fmt yuv420p10le -c:v libsvtav1 hdr_pq_av1.mkv
```

- `hdr_pq.mkv`, `hdr_pq.mp4`: HEVC Main10, PQ, BT.2020, mastering display 1000/0.005 nits, MaxCLL 1000, MaxFALL 400 (container and SEI).
- `hdr_hlg.mkv`: HEVC Main10, HLG, BT.2020, no HDR10 metadata.
- `hdr_pq_nometa.mkv`: HEVC Main10, PQ in the SPS VUI only: no container colour tags, no mastering metadata.
- `hdr_pq_av1.mkv`: AV1 10-bit, PQ, BT.2020 with mastering display and content light level.
