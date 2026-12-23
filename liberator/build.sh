#!/bin/sh
set -e
cd "$(dirname "$0")"
cargo build --release --locked
cp target/x86_64-pc-windows-gnu/release/liberator.dll exe/Liberator.dll
(cd exe && cargo build --release --locked)
mkdir -p ../build
cp exe/target/x86_64-pc-windows-gnu/release/Liberator.exe ../build/Liberator.exe
echo "liberator -> ../build/Liberator.exe"
