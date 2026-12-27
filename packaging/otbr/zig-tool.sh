#!/bin/sh
# Compiler, archiver and so on for the build systems, which expect one program per tool: called
# through a symbolic link named after the tool. ZIG_TARGET is the target triple.
set -e
case "$(basename "$0")" in
    cc) exec "$ZIG" cc -target "$ZIG_TARGET" "$@" ;;
    c++) exec "$ZIG" c++ -target "$ZIG_TARGET" "$@" ;;
    ar) exec "$ZIG" ar "$@" ;;
    ranlib) exec "$ZIG" ranlib "$@" ;;
    objcopy) exec "$ZIG" objcopy "$@" ;;
    *) echo "unknown tool $0" >&2; exit 2 ;;
esac
