#!/bin/bash
# GN invokes the compiler from the worktree's build directory. Match the
# source suffix even when another checkout owns the linked ANGLE tree.
metal=src/libANGLE/renderer/metal
for source in "$@"; do
    case "$source" in
        */"$metal/FrameBufferMtl.mm"|*/"$metal/DisplayMtl.mm"|*/"$metal/SurfaceMtl.mm")
            exec "${@/#$source/${source##*/}}" -iquote "${source%/*}" -Xclang -fdepfile-entry=aim-cc.sh
            ;;
    esac
done
exec "$@"
