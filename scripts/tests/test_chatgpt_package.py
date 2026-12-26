import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[2]
PACKAGER = ROOT / 'scripts' / 'package_chatgpt.py'
SKILL = 'skills/arana-evidence-audit/SKILL.md'


class ChatGPTPackageTests(unittest.TestCase):
    def test_builds_reproducible_self_contained_skills_only_zip(self):
        scratch = ROOT / 'artifacts'
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as tmp:
            first, second = (Path(tmp) / name for name in ('first.zip', 'second.zip'))
            for path in (first, second):
                result = subprocess.run([sys.executable, str(PACKAGER), '--out', str(path)],
                                        cwd=tmp, text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(first.read_bytes(), second.read_bytes())
            with zipfile.ZipFile(first) as archive:
                self.assertIsNone(archive.testzip())
                self.assertCountEqual(archive.namelist(), [
                    'plugin.json', 'LICENSE', 'assets/icon.png', SKILL,
                    'skills/arana-evidence-audit/references/export-format.md',
                ])
                manifest = json.loads(archive.read('plugin.json'))
                self.assertEqual(manifest['name'], 'arana-evidence-audit')
                settings = manifest['extensions']['com.openai']
                self.assertEqual(settings['onboardingSkill'], './' + SKILL)
                self.assertNotIn('requires_local_executor', settings)
                interface = settings['interface']
                for key in ('logo', 'composerIcon'):
                    self.assertIn(interface[key].removeprefix('./'), archive.namelist())
                self.assertLessEqual(len(interface['shortDescription']), 30)
                self.assertIn(b'name: arana-evidence-audit\n', archive.read(SKILL))
