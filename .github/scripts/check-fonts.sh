#!/usr/bin/env sh
set -eu

# Fails when a font the tests draw with is not installed. The tests skip what a
# machine has no font for, so on CI a missing one would pass unnoticed.

status=0
for family in "DejaVu Sans" "Noto Color Emoji"; do
    found=$(fc-match -f '%{family[0]}' "$family")
    if [ "$found" != "$family" ]; then
        echo "::error::$family is not installed, fontconfig answers with $found"
        status=1
    fi
done
exit $status
