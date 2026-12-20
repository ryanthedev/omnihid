#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
python3 -c 'import omnimic; omnimic.build()'
python3 -m unittest -v test_omnimic
swiftc -module-cache-path build/cache -D TEST_JITTER Audio.swift omnimic-sink.swift TestJitter.swift -o build/test-jitter
build/test-jitter
