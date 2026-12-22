"""Build an isolated Metal backend using the pinned ANGLE build's Ninja commands."""
import json
import sys
from pathlib import Path
import shlex
import shutil
import subprocess

here = Path(__file__).resolve().parent
root = here.parents[1]
build = (root / "_build/angle-source/out/AimRelease").resolve()
out = Path(sys.argv[1]).resolve() if len(sys.argv) == 2 else root / "target/aim/gpu-study/angle"
out.mkdir(exist_ok=True, parents=True)
metal = build.parents[1] / "src/libANGLE/renderer/metal"
sources = [metal / "mtl_command_buffer.mm", metal / "ShaderMtl.mm", metal.parents[1] / "Shader.cpp",
           build.parents[1] / "src/libGLESv2/global_state.cpp"]
library = "libGLESv2.dylib"
commands = json.loads(subprocess.check_output(
    ["ninja", "-t", "compdb", "-x", "objcxx", "cxx", "solink"], cwd=build))
for source in sources:
    shutil.copyfile(source, out / source.name)
for patch in ("metal-queue.patch", "metal-translation.patch", "egl-session.patch"):
    subprocess.run(["patch", "-s", "-F", "0", "-i", here / patch], cwd=out, check=True)
objects = {}
for source in sources:
    cc = next(c for c in commands if (build / c["file"]).resolve() == source)
    obj = out / (source.name + ".o")
    objects[cc["output"]] = str(obj)
    args = shlex.split(cc["command"])
    args[args.index(cc["file"])] = str(out / source.name)
    args[args.index("-o") + 1] = str(obj)
    args[args.index("-MF") + 1] = str(out / (source.name + ".d"))
    subprocess.run([*args, "-iquote", source.parent], cwd=build, check=True)
link = next(c for c in commands if c["output"] == library)
# Ninja expands the linker's quoted response file as one argument.
args = shlex.split(link["command"])
inputs = shlex.split(args.pop())
for original, replacement in objects.items():
    inputs[inputs.index(original)] = replacement
args[args.index("-o") + 1] = str(out / library)
args[args.index("-Wcrl,tocname,./" + library + ".TOC")] = "-Wcrl,tocname," + str(out / (library + ".TOC"))
subprocess.run(["env", *args, *inputs], cwd=build, check=True)
for lib in build.glob("*.dylib"):
    if lib.name != library:
        shutil.copy2(lib, out / lib.name)
