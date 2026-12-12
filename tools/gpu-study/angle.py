"""Build an isolated Metal backend using the pinned ANGLE build's Ninja commands."""
import json
from pathlib import Path
import shlex
import shutil
import subprocess

here = Path(__file__).resolve().parent
root = here.parents[1]
build = root / "_build/angle-source/out/AimRelease"
out = root / "target/aim/gpu-study/angle"
out.mkdir(exist_ok=True, parents=True)
metal = build.parents[1] / "src/libANGLE/renderer/metal"
source = "mtl_command_buffer.mm"
library = "libGLESv2.dylib"
commands = json.loads(subprocess.check_output(
    ["ninja", "-t", "compdb", "-x", "objcxx", "solink"], cwd=build))
cc = next(c for c in commands if c["file"].endswith("/" + source))
link = next(c for c in commands if c["output"] == library)
shutil.copyfile(metal / source, out / source)
subprocess.run(["patch", "-s", "-F", "0", "-i", here / "metal-queue.patch"], cwd=out, check=True)
obj = out / "queue.o"
args = shlex.split(cc["command"])
args[args.index(cc["file"])] = str(out / source)
args[args.index("-o") + 1] = str(obj)
args[args.index("-MF") + 1] = str(out / "queue.d")
subprocess.run([*args, "-iquote", metal], cwd=build, check=True)
# Ninja expands the linker's quoted response file as one argument.
args = shlex.split(link["command"])
inputs = shlex.split(args.pop())
inputs[inputs.index(cc["output"])] = str(obj)
args[args.index("-o") + 1] = str(out / library)
args[args.index("-Wcrl,tocname,./" + library + ".TOC")] = "-Wcrl,tocname," + str(out / (library + ".TOC"))
subprocess.run(["env", *args, *inputs], cwd=build, check=True)
for lib in build.glob("*.dylib"):
    if lib.name != library:
        shutil.copy2(lib, out / lib.name)
