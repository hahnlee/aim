#!/bin/bash
# GN invokes the compiler from out/AimRelease. Compile the patched copy
# there so other builds sharing the pinned checkout see pristine sources.
source_file=../../src/libANGLE/renderer/metal/FrameBufferMtl.mm
exec "${@/#$source_file/FrameBufferMtl.mm}"
