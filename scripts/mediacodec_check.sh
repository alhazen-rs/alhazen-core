#!/usr/bin/env bash
# Decodes test videos on a phone (USB debugging on) with its own decoders and compares every
# picture with the known-correct MD5s.
#   scripts/mediacodec_check.sh <folder with videos and <video>.md5 files>...
# Needs adb, the Android NDK (ANDROID_NDK_HOME) and the phone's Rust target.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${ANDROID_NDK_HOME:?set it to the NDK folder}"
api=24
case "$(adb shell getprop ro.product.cpu.abi | tr -d '\r')" in
    arm64-v8a) target=aarch64-linux-android clang=aarch64-linux-android$api-clang ;;
    armeabi-v7a) target=armv7-linux-androideabi clang=armv7a-linux-androideabi$api-clang ;;
    x86_64) target=x86_64-linux-android clang=x86_64-linux-android$api-clang ;;
    *) echo "unknown phone CPU" >&2; exit 2 ;;
esac
linker="CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER"
export "$linker=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/$clang"
cargo build --release --target "$target" --no-default-features --features native,mediacodec --example mediacodec-check
dir=/data/local/tmp/alhazen
adb shell mkdir -p $dir
adb push -q "${CARGO_TARGET_DIR:-target}/$target/release/examples/mediacodec-check" $dir/ >/dev/null
echo "$(adb shell getprop ro.product.manufacturer | tr -d '\r') $(adb shell getprop ro.product.model | tr -d '\r'), Android $(adb shell getprop ro.build.version.release | tr -d '\r'), $(adb shell getprop ro.board.platform | tr -d '\r')"
pass=0 fail=0 refused=0
for folder in "$@"; do
    for md5 in "$folder"/*.md5; do
        video=${md5%.md5} name=$(basename "${md5%.md5}")
        [ -f "$video" ] || continue
        adb push -q "$video" "$dir/$name" >/dev/null
        ten=""
        case "$name" in *10bit*|*ten_bit*|*hdr_*) ten="ALHAZEN_TEN_BIT=1 " ;; esac
        out=$(adb shell "cd $dir && ${ten}timeout 60 ./mediacodec-check '$name' 2>&1" </dev/null | tr -d '\r') || true
        want=$(grep -oE '[0-9a-f]{32}' "$md5")
        got=$(echo "$out" | awk '$1 ~ /^[0-9]+$/ && NF == 3 {print $3}')
        right=$(paste -d' ' <(echo "$got") <(echo "$want") | awk 'NF == 2 && $1 == $2' | wc -l)
        total=$(echo "$want" | wc -l) count=$(echo "$got" | grep -c . || true)
        if [ "$right" = "$total" ] && [ "$count" = "$total" ]; then
            verdict=PASS pass=$((pass + 1))
        elif echo "$out" | grep -q '^FAIL' && [ "$right" = "$count" ]; then
            # Everything it gave was right, then it said no: the player goes on with another decoder.
            verdict="REFUSED ($right right)" refused=$((refused + 1))
        else
            verdict="FAIL ($right/$total right, $count decoded)" fail=$((fail + 1))
        fi
        printf '%-46s %s | %s\n' "$name" "$verdict" "$(echo "$out" | grep -vE '^[0-9]+ [0-9]+x' | tail -1)"
    done
done
echo "== $pass passed, $fail failed, $refused refused by the phone"
