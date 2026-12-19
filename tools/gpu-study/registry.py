"""Derive the renderer protocol from the same signatures as gen-gpu-thunks.py."""
import argparse
import re
import runpy
import xml.etree.ElementTree as ET
from pathlib import Path

here = Path(__file__).resolve().parent
root = here.parents[1]
thunks = runpy.run_path(str(here.parent / "gen-gpu-thunks.py"))
scalars = thunks["SCALARS"]
handles = {
    "EGLDisplay": "display", "EGLConfig": "configs", "EGLSurface": "surfaces",
    "EGLContext": "contexts", "EGLImage": "images", "EGLImageKHR": "images",
    "GLeglImageOES": "images", "EGLSync": "syncs", "EGLSyncKHR": "syncs",
    "EGLStreamKHR": "streams", "EGLDeviceEXT": "devices",
    "EGLNativePixmapType": "pixmaps", "EGLClientBuffer": "buffers",
    "GLeglClientBufferEXT": "buffers",
}


# These entry points end in the original Android EGL loader or the guest
# driver. In particular, a native fence must stay a guest descriptor.
ANDROID = {
    "eglCreatePlatformWindowSurface", "eglCreatePlatformWindowSurfaceEXT",
    "eglCreateWindowSurface", "eglDupNativeFenceFDANDROID", "eglGetDisplay",
    "eglGetNativeClientBufferANDROID", "eglGetPlatformDisplayEXT",
}

# The Metal backend exposes no VkImage, D3D stream or Vulkan pNext chain.
FOREIGN = {
    "eglExportVkImageANGLE", "eglStreamPostD3DTextureANGLE",
    "glTexStorageMemFlags2DANGLE", "glTexStorageMemFlags2DMultisampleANGLE",
    "glTexStorageMemFlags3DANGLE", "glTexStorageMemFlags3DMultisampleANGLE",
}


def pointer(c, p, size):
    """Byte counts for flat payloads. Offsets, retained pointers and fds need their own transport."""
    name, arg = c.name, p.name
    args = {a.name for a in c.params}
    width = scalars.get(p.base, (None, None, 1))[2]
    direction = "input" if p.const or name.startswith(("glDelete", "glSelect")) else "output"
    if size == "COMPSIZE(primcount)" and "drawcount" in args:
        size = "drawcount"
        if arg == "instanceCounts":
            width = 4
    if arg == "ptr" and "ObjectPtrLabel" in name:
        return "sync", "0"
    if name == "glGetTexImageANGLE" and arg == "pixels":
        return "transfer", "texture_span(target,level,format,type)"
    if name == "glGetCompressedTexImageANGLE" and arg == "pixels":
        return "transfer", "compressed_span(target,level)?"
    if name == "glGetRenderbufferImageANGLE" and arg == "pixels":
        return "transfer", "renderbuffer_span(target,format,type)"
    if arg == "indirect":
        return "transfer", "indirect_offset()"
    if arg == "indices" and p.pointers == 1:
        return "transfer", "index_span(count,type)"
    if name.startswith("glCompressedTex") and arg == "data":
        return "transfer", "compressed(imageSize)"
    if name.startswith("glClearTex") and arg == "data":
        return "input", "pixel_bytes(format,type)"
    if name.startswith("glTex") and arg == "pixels":
        depth = "depth" if "depth" in args else "-1"
        cap = "bufSize" if "bufSize" in args else "-1"
        return "transfer", f"unpack(width,height,{depth},format,type,{cap})"
    if name.startswith(("glReadnPixels", "glReadPixels")):
        if arg in ("length", "rows", "columns"):
            return "output", "4"
        return "transfer", "pack(width,height,format,type,bufSize)"
    if name.startswith("gl") and arg == "attrib_list":
        return "attrs", "4"
    if p.pointers == 2 and arg == "indices":
        counts = "counts" if "counts" in args else "count"
        draws = "drawcount" if "drawcount" in args else "primcount"
        return "multi", f"({counts},type,{draws})"
    if p.pointers > 1:
        if p.base == "GLchar" and p.const:
            return "strings", "uniformCount" if "uniformCount" in args else "count"
        return None
    if arg in ("indices", "indirect", "pointer", "ptr", "pixels", "imageCreateInfoPNext"):
        return None
    if name.startswith(("glReadnPixels", "glClearTex", "glCompressedTex")):
        return None
    if name.startswith("egl"):
        if name == "eglProgramCachePopulateANGLE" and arg in ("key", "binary"):
            return "input", arg + "size"
        if arg == "attrib_list":
            return "attrs", str(width)
        if arg == "rects":
            return "input", "16*" + c.params[-1].name
        if p.base not in scalars:
            return None
        size = {"names": "numTimestamps", "values": "numTimestamps", "timestamps": "numTimestamps",
                "rates": "rate_size", "formats": "max_formats", "modifiers": "max_modifiers",
                "external_only": "max_modifiers"}.get(arg, "1")
    elif p.const and p.base == "GLchar":
        return "string", "length" if "length" in args else "-1"
    elif name.startswith("glGetFramebufferPixelLocalStorage") and arg == "params":
        size = "components(pname)"
        if "paramCount" in args:
            size += ".min(paramCount)"
    elif name.endswith("RobustANGLE"):
        if arg == "length":
            size = "1"
        elif "paramCount" in args:
            size = "paramCount"
        elif "bufSize" in args:
            size = "bufSize"
        else:
            return None
    elif name.startswith("glGetVertexAttrib") and "Robust" not in name:
        size = "components(pname)"
    elif name == "glGetPerfMonitorCounterInfoAMD":
        return "output", "perf_bytes(pname)"
    elif name == "glGetActiveUniformsiv":
        size = "uniformCount"
    elif name.startswith("glGetUnsignedByte"):
        size = "16"
    elif name in ("glGetIntegeri_v", "glGetBooleani_v", "glGetInteger64i_v"):
        size = "components(target)"
    elif name.startswith("glGetnUniform"):
        return "output", "bufSize"
    elif size and size.startswith("COMPSIZE(") and size[9:-1] in args and size[9:-1] in (
            "numTextures", "numBufferBarriers", "numTextureBarriers", "primcount", "uniformCount", "count"):
        size = size[9:-1]
        if arg == "instanceCounts":
            width = 4
    elif not size or "COMPSIZE" in size:
        if name.startswith("glClearBuffer"):
            return direction, "clear_bytes(buffer)"
        if name.startswith(("glGetUniform", "glGetActiveUniformBlock", "glGetBooleanv", "glGetInteger64v",
                            "glGetFixedv", "glGetPerfMonitorCounterInfo", "glGetProgramiv")):
            return None
        if name.startswith("glGetMultisample"):
            size = "2"
        elif name == "glCreateMemoryObjectsEXT":
            size = "n"
        elif name == "glDebugMessageControlKHR":
            size = "count"
        elif "pname" in args and any(k in name for k in ("TexParameter", "SamplerParameter", "Light", "Material", "Fog", "TexEnv", "TexGen", "PointParameter")):
            size = "components(pname)"
        elif name.startswith(("glGet", "glMemoryObjectParameter", "glSemaphoreParameter")):
            size = "1"
        else:
            return None
    if size == "dataSize / 4":
        return direction, "dataSize"
    if not all(a in args for a in re.findall(r'[A-Za-z_]\w*', size) if a not in ('components', 'min')):
        return None
    return direction, f"{width}*{size}"


def entry(c, node, index):
    types, buffers, objects = [], [], []
    if c.ret.pointers or c.ret.base not in {*scalars, *handles, "void"}:
        return None
    for i, (p, x) in enumerate(zip(c.params, node.findall("param"))):
        if p.name in ("native_pixmap", "native_device") and p.pointers:
            objects.append(f"a{i}:" + ("pixmaps" if p.name == "native_pixmap" else "native_objects"))
            ty = "usize"
        elif p.pointers:
            info = pointer(c, p, x.get("len"))
            if not info:
                return None
            kind, length = info
            for j, a in enumerate(c.params):
                length = re.sub(rf"\b{a.name}\b", f"(a{j} as i64)", length)
            if kind == "sync":
                objects.append(f"a{i}:glsync")
            else:
                buffers.append(f"a{i}:{kind}({length})")
            ty = "usize"
        elif p.base == "EGLClientBuffer" and c.name in ("eglCreateImage", "eglCreateImageKHR"):
            objects.append(f"a{i}:texture(a2)")
            ty = "usize"
        elif p.base in handles:
            objects.append(f"a{i}:{handles[p.base]}")
            ty = "usize"
        elif p.base in scalars:
            ty = scalars[p.base][0]
        else:
            return None
        types.append(f"a{i}:{ty}")
    buffers.sort(key=lambda b: ":transfer(" in b or ":multi(" in b)
    prepare = ""
    positions = {p.name: f"a{i}" for i,p in enumerate(c.params)}
    if c.name.startswith("glMultiDraw") and "indirect" not in positions:
        draws = positions.get("drawcount") or positions["primcount"]
        counts = positions.get("counts") or positions["count"]
        if "indices" in positions:
            base = positions.get("baseVertices", positions.get("basevertex", "0"))
            prepare = f" multi_indexed({positions['indices']}, {counts}, {positions['type']}, {draws}, {base})"
        else:
            first = positions.get("firsts") or positions["first"]
            prepare = f" multi_sequential({first}, {counts}, {draws})"
    elif c.name.startswith("glDraw") and "indices" in positions:
        base = positions.get("basevertex", "0")
        prepare = f" indexed({positions['indices']}, {positions['count']}, {positions['type']}, {base})"
    elif c.name.startswith("glDrawArrays") and "first" in positions:
        prepare = f" sequential({positions['first']}, {positions['count']})"
    ret = "unit" if c.ret.base == "void" else handles.get(c.ret.base) or scalars[c.ret.base][0]
    return f"    {index} {c.name}({', '.join(types)}) -> {ret} [{', '.join(objects)}] [{', '.join(buffers)}]{prepare};"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", type=Path, metavar="DYLIB",
                        help="check generated protocol and compiled proxy exports")
    args = parser.parse_args()
    registry = {}
    for file in ["third_party/EGL-Registry/src/api/egl.xml", "scripts/egl_angle_ext.xml",
                 "third_party/OpenGL-Registry/src/xml/gl.xml", "scripts/gl_angle_ext.xml"]:
        for node in ET.parse(root / "_build/angle-source" / file).iter("command"):
            if node.find("proto") is not None:
                registry.setdefault(node.findtext("proto/name"), node)
    table = (root / "crates/aim-host-gpu/src/table.rs").read_text()
    manual = set()
    for file in ["client.rs", "proxy.rs", "calls.rs", "arrays.rs"]:
        manual.update(re.findall(r"(?<!::)\b(?:gl|egl)[A-Z]\w+", (here / file).read_text()))
    manual.update(re.findall(r'(?:fn |query!\()((?:gl|egl)[A-Z]\w+)', (here / "queries.rs").read_text()))
    lines = ["// @generated by registry.py using the pinned ANGLE registry.", "registry! {"]
    for index, name in enumerate(re.findall(r'name: c"(\w+)"', table)):
        if name in manual | ANDROID | FOREIGN:
            continue
        node = registry[name]
        line = entry(thunks["Command"](node, "gl"), node, index)
        if line:
            lines.append(line)
        else:
            raise SystemExit(f"no renderer transport for {name}")
    output = here / "registry.rs"
    code = "\n".join(lines + ["}", ""])
    if args.check is None:
        output.write_text(code)
        return
    if code != output.read_text():
        raise SystemExit("stale registry.rs, run tools/gpu-study/registry.py")
    names = set(re.findall(r'name: c"(\w+)"', table))
    expected = names - ANDROID - FOREIGN
    actual = thunks["exports"](str(args.check)) & names
    if expected != actual:
        raise SystemExit(f"missing {sorted(expected-actual)}, unexpected {sorted(actual-expected)}")
    print(f"{len(actual)} renderer exports, {len(ANDROID)} Android, "
          f"{len(FOREIGN)} other backends, {len(names)} table entries")


if __name__ == "__main__":
    main()
