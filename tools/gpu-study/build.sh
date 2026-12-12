set -eu
cd "$(dirname "$0")/../.."
out=target/aim/gpu-study
angle="$PWD/_build/angle-source/out/AimRelease"
mkdir -p "$out"
rustc --edition=2024 -O tools/gpu-study/server.rs -L "$angle" -l EGL -l GLESv2 -l objc -C link-arg=-Wl,-rpath,"$angle" -o "$out/daemon"
rustc --edition=2024 -O --crate-type cdylib tools/gpu-study/client.rs -o "$out/libEGL.dylib"
rustc --edition=2024 -O tools/gpu-study/native.rs -o "$out/native"
