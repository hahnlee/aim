set -eu
cd "$(dirname "$0")/../.."
out=target/aim/gpu-study
angle="$PWD/$out/angle"
python3 tools/gpu-study/angle.py
mkdir -p "$out"
export CARGO_TARGET_DIR="$PWD/target/aim-host-build"
cargo build --release --locked -j 2 -p gles --target aarch64-linux-android
cp "$CARGO_TARGET_DIR/aarch64-linux-android/release/libgles.so" "$out/libGLES_aim.so"
cargo rustc --release --locked -j 2 -p aim-host-gpu --features gpu-study --example gpu_daemon -- \
    -L "$angle" -l EGL -l GLESv2 -l objc -C link-arg=-Wl,-rpath,"$angle"
cargo build --release --locked -j 2 -p aim-host-gpu --example gpu_client --example gpu_native
cp "$CARGO_TARGET_DIR/release/examples/gpu_daemon" "$out/daemon"
cp "$CARGO_TARGET_DIR/release/examples/libgpu_client.dylib" "$out/libEGL.dylib"
cp "$CARGO_TARGET_DIR/release/examples/gpu_native" "$out/native"
