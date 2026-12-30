# Shared by prepare.sh and from-cache.sh. The caller owns the temporary tree.
extract_bottles() {
    local tmp=$1 cache package
    cache=$(brew --cache)
    for package in libkrun@1--1.19.8 libkrunfw@5--5.6.5 molten-vk--1.4.2 libepoxy--1.5.10; do
        if [[ ! -f "$cache/$package" ]]; then
            echo "Missing $package in $cache. See probes/macos/README.md for supported versions." >&2
            return 1
        fi
        tar -xf "$cache/$package" -C "$tmp"
    done
    KRUN="$tmp/libkrun@1/1.19.8"
    firmware="$tmp/libkrunfw@5/5.6.5/lib"
    molten="$tmp/molten-vk/1.4.2/lib"
    epoxy="$tmp/libepoxy/1.5.10/lib"
}

# The executor clears the environment. Set the dynamic library search
# path only for the signed helper and preserve each argument verbatim.
write_helper() {
    local output=$1 libs=$2 helper=$3
    {
        echo '#!/bin/bash'
        printf 'export DYLD_LIBRARY_PATH=%q\n' "$libs"
        printf 'exec %q "$@"\n' "$helper"
    } > "$output"
    chmod 700 "$output"
}
