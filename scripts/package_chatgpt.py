#!/usr/bin/env python3
"""Build the standalone Arana Evidence Audit ZIP for the ChatGPT Directory."""
import argparse
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / 'integrations' / 'chatgpt'
OUTPUT = ROOT / 'arana-chatgpt-plugin.zip'
SKILL = 'skills/arana-evidence-audit'
FILES = {
    'plugin.json': SOURCE / 'plugin.json',
    'LICENSE': ROOT / 'LICENSE',
    'assets/icon.png': ROOT / '.claude-plugin' / 'icon.png',
    f'{SKILL}/SKILL.md': SOURCE / SKILL / 'SKILL.md',
    f'{SKILL}/references/export-format.md': SOURCE / SKILL / 'references/export-format.md',
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, default=OUTPUT)
    output = parser.parse_args().out
    # Read the fixed inputs before opening the output. No workspace globbing.
    payloads = [(name, source.read_bytes()) for name, source in sorted(FILES.items())]
    with ZipFile(output, 'w', compression=ZIP_DEFLATED) as archive:
        for name, data in payloads:
            info = ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            info.external_attr = 0o100644 << 16
            archive.writestr(info, data, compress_type=ZIP_DEFLATED)
    print(output.resolve())


if __name__ == '__main__':
    main()
