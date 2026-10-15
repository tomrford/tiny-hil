#!/bin/sh
# Rebuilds the fixtures with TI's C2000 compiler (cl2000 on PATH).
# fixture-dwarf3.out: DWARF 3, types inline (supported).
# fixture-dwarf4.out: DWARF 4 with .debug_types type units (rejected with a hint).
set -eu
cd "$(dirname "$0")"
flags="-v28 -ml -mt --float_support=fpu32 --abi=eabi -Ooff --symdebug:dwarf"
for v in 3 4; do
    mkdir -p obj$v
    cl2000 $flags --symdebug:dwarf_version=$v --obj_directory=obj$v fixture.c -z --zero_init=off --diag_suppress=10063 fixture.cmd -o fixture-dwarf$v.out
    rm -rf obj$v
done
