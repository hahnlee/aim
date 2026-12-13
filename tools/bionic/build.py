"""Link arm64 Runtime APEX libc on macOS. See docs/build.md."""
import difflib
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def abi(readelf, library):
    """Include private and undefined symbols. Function sizes may change."""
    text = subprocess.check_output(
        [readelf, "-W", "-h", "--dyn-syms", "-d", "-l", "-n", library], text=True)
    entries = []
    note = None
    for line in text.splitlines():
        fields = line.split()
        if re.match(r"^\s*\d+:\s+[0-9a-f]+\s+\d+\s+", line) and len(fields) >= 8:
            _, _, size, kind, binding, visibility, section, name = fields[:8]
            direction = "import" if section == "UND" else "export"
            entry = f"{direction} {name} {kind} {binding} {visibility}"
            entries.append(entry + (" " + size if kind in ("OBJECT", "TLS") else ""))
        elif fields and fields[0] in ("Machine:", "Class:", "Data:", "Type:"):
            entries.append(" ".join(fields))
        elif line.startswith("Displaying notes found in:"):
            note = fields[-1]
        elif note in (".note.android.ident", ".note.android.pad_segment") and "description data:" in line:
            entries.append(note + " " + line.strip())
        elif "Build ID:" in line:
            entries.append("build-id")
        elif any(tag in line for tag in ("(NEEDED)", "(SONAME)", "(FLAGS)", "(FLAGS_1)")):
            entries.append(line.split("(", 1)[1])
        elif fields and fields[0] == "TLS":
            entries.append("TLS " + " ".join(fields[4:]))
        elif fields and fields[0] in ("LOAD", "GNU_RELRO", "GNU_STACK", "GNU_EH_FRAME"):
            entries.append(fields[0] + " " + " ".join(fields[6:]))
    for prefix in ("build-id", ".note.android.ident ", ".note.android.pad_segment "):
        if not any(e.startswith(prefix) for e in entries):
            raise ValueError(f"missing {prefix.strip()} in {library}")
    if not any(e.startswith("export realpath@@LIBC ") for e in entries):
        raise ValueError(f"missing versioned realpath in {library}")
    return sorted(entries)


def build(out, ndk, image, generator, unwind, work):
    tools = ndk / "bin"
    cc = tools / "aarch64-linux-android35-clang"
    ar = tools / "llvm-ar"
    readelf = tools / "llvm-readelf"
    src = out / "src"
    libc = src / "libc"
    runtime = image / "apex/com.android.runtime/lib64/bionic"
    reference = abi(readelf, runtime / "libc.so")
    version = work / "arm64.map"
    run = subprocess.check_call
    run([sys.executable, generator, "arm64", libc / "libc.map.txt", version])

    # libc/Android.bp: libc_common_shared, libc_sources_shared and libc_init_dynamic.
    archive = work / "libc.a"
    shutil.copyfile(ndk / "sysroot/usr/lib/aarch64-linux-android/libc.a", archive)
    run([ar, "d", archive, "libc_init_static.o", "dl_iterate_phdr_static.o",
         "dynamic_function_dispatch.o", "malloc_common.o", "android_mallopt.o",
         "heap_tagging.o", "gwp_asan_wrappers.o"])
    includes = [libc, libc / "include", libc / "async_safe/include", libc / "bionic",
                libc / "platform", libc / "kernel/uapi/asm-arm64", libc / "kernel/uapi",
                libc / "kernel/android/uapi", src]
    flags = ["-D_LIBC", "-D_GNU_SOURCE", "-D__BIONIC_BUILD_FOR_PLATFORM", "-DUSE_SCUDO",
             "-DBIONIC_DYNAMIC_DISPATCH", "-fPIC", "-O2", "-fno-builtin",
             "-ffunction-sections", "-fdata-sections", "-fstack-protector-strong",
             *["-I" + str(p) for p in includes]]

    def compile_one(source):
        obj = work / (source.stem + ".o")
        cpp = []
        if source.suffix == ".cpp":
            cpp = ["-nostdinc++", "-std=gnu++20", "-fno-exceptions", "-fno-rtti"]
        if source.stem == "crtbrand":
            cpp.append("-DPLATFORM_SDK_VERSION=36")
        if source.stem == "libc_init_dynamic":
            cpp.append("-fno-stack-protector")
        run([cc, *flags, *cpp, "-c", source, "-o", obj])
        return obj

    crt = libc / "arch-common/bionic"
    objects = [compile_one(crt / "crtbegin_so.c"), compile_one(crt / "crtbrand.S"),
               compile_one(crt / "crt_pad_segment.S"),
               compile_one(libc / "arch-arm64/dynamic_function_dispatch.cpp"),
               compile_one(src / "libdl/libdl_android.cpp")]
    for name in ("libc_init_dynamic", "malloc_common_dynamic", "android_profiling_dynamic",
                 "NetdClient", "malloc_heapprofd", "malloc_common", "android_mallopt",
                 "heap_tagging", "gwp_asan_wrappers"):
        objects.append(compile_one(libc / "bionic" / (name + ".cpp")))

    end = compile_one(crt / "crtend_so.S")
    sources = [work / name for name in ("realpath.cpp", "sysinfo.cpp")]
    for source in sources:
        shutil.copyfile(libc / "bionic" / source.name, source)
    builtins = ndk / "lib/clang/19/lib/linux/libclang_rt.builtins-aarch64-android.a"
    for variant in ("control", "candidate"):
        for source in sources:
            if variant == "candidate":
                patch = Path(__file__).with_name(source.stem + ".patch")
                run(["patch", "-F0", source, patch])
            run([ar, "rcs", archive, compile_one(source)])
        lib = work / (variant + ".so")
        run([cc, "-shared", "-nostdlib", "-Wl,-soname,libc.so,--gc-sections,-z,defs",
             "-Wl,--build-id=sha1,-z,separate-loadable-segments",
             "-Wl,--version-script=" + str(version), "-Wl,--whole-archive", *objects,
             archive, unwind, "-Wl,--no-whole-archive", builtins,
             image / "system/lib64/ld-android.so", runtime / "libdl.so", end, "-o", lib])
        run([tools / "llvm-strip", "--strip-debug", lib])
        actual = abi(readelf, lib)
        if actual != reference:
            raise ValueError("\n".join(difflib.unified_diff(reference, actual, "image", variant)))
    (out / "control").mkdir(exist_ok=True)
    (work / "control.so").replace(out / "control/libc.so")
    (work / "candidate.so").replace(out / "libc.so")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=sys.argv[1]) as directory:
        build(*map(Path, sys.argv[1:]), Path(directory))
