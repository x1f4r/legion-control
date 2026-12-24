#!/bin/sh
# Stands in for the C compiler and archiver of another system while its Rust code is only linted.
# Nothing is linked then, so all a build script needs is that the file it asked for is there.
# scripts/check-clippy.sh sets this up.
[ "$1" = -E ] && exec cc "$@"
while [ $# -gt 0 ]; do
  case $1 in
    -o | cq | s) : > "$2"; exit ;;
    [-/]out:*) : > "${1#?out:}"; exit ;;
  esac
  shift
done
# Declines everything else, such as being asked whether it is the compiler of Visual Studio.
exit 1
