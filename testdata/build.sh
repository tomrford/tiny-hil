#!/bin/sh
# Rebuilds fixture.out with TI's C2000 compiler (cl2000 on PATH), with
# DWARF 4 debug information.
set -eu
cd "$(dirname "$0")"
mkdir -p obj
cl2000 -v28 -ml -mt --float_support=fpu32 --abi=eabi -Ooff \
    --symdebug:dwarf --symdebug:dwarf_version=4 --obj_directory=obj \
    fixture.c fixture_start.asm -z --zero_init=off fixture.cmd -o fixture.out
rm -rf obj
