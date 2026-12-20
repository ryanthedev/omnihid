#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
python3 -c 'import omnimic; omnimic.build()'
python3 -m unittest -v test_omnimic
