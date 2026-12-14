"""Verify exact public bytes even in regions with Cloudflare Web Analytics."""
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


verify_assets = runpy.run_path(str(Path(__file__).with_name("verify-worker")))["verify_assets"]
PAGE = b"<body>Original text.\n</body>\n</html>\n"
BEACON = (
    b'<script type="module" src="https://static.cloudflareinsights.com/beacon.min.js/v' + b"a" * 45 +
    b'" integrity="sha512-' + b"A" * 86 + b'==" '
    b"""data-cf-beacon='{"version":"2024.11.0","token":"0123456789abcdef0123456789abcdef","r":1,"spa":2}' """
    b'crossorigin="anonymous"></script>\n'
)


def insert(script):
    return PAGE.replace(b"</body>", script + b"</body>")


class PublicAssets(unittest.TestCase):
    def verify(self, actual, *, opt_in=True, name="index.html", status=200):
        with TemporaryDirectory() as directory, patch("http.client.HTTPSConnection") as https:
            root = Path(directory)
            (root / "assets").mkdir()
            (root / "assets" / name).write_bytes(PAGE)
            response = https.return_value.getresponse.return_value
            response.status = status
            response.read.return_value = actual
            with redirect_stdout(StringIO()) as log:
                verify_assets(root, "example.org", opt_in)
            return log.getvalue()

    def test_exact_bytes_with_or_without_opt_in(self):
        for enabled in (False, True):
            self.assertIn("insertions: 0", self.verify(PAGE, opt_in=enabled))

    def test_one_beacon_only_when_enabled_for_html(self):
        self.assertIn("insertions: 1", self.verify(insert(BEACON)))
        deferred = BEACON.replace(b'type="module"', b'defer').replace(b',"spa":2', b'')
        self.assertIn("insertions: 1", self.verify(insert(deferred)))
        for options in ({"opt_in": False}, {"name": "script.js"}, {"status": 404}):
            with self.subTest(options=options), self.assertRaises(SystemExit):
                self.verify(insert(BEACON), **options)

    def test_rejects_modified_html_or_scripts(self):
        for change in (
            insert(BEACON).replace(b"Original", b"Altered"),
            insert(BEACON).rstrip(),
            PAGE + BEACON,
            insert(BEACON * 2),
            insert(BEACON.replace(b".com/", b".com.example.org/")),
            insert(BEACON.replace(b'type="module"', b'defer src="/other"')),
            insert(BEACON.replace(b'type="module"', b'defer onload="alert()"')),
            insert(BEACON.replace(b"</script>", b"alert()</script>")),
            insert(BEACON.replace(b"sha512-", b"sha256-")),
            insert(BEACON.replace(b"012345", b"")),
            insert(BEACON.replace(b'"spa":2', b'"spa":"other"')),
            insert(BEACON.replace(b'"r":1', b'"send":{"to":"https://example.org"}')),
        ):
            with self.subTest(change=change), self.assertRaises(SystemExit):
                self.verify(change)


if __name__ == "__main__":
    unittest.main()
