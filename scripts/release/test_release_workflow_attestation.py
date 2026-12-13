"""Contract tests for the provenance the release workflow publishes."""

from __future__ import annotations

import unittest
from pathlib import Path

RELEASE_WORKFLOW = Path(__file__).resolve().parents[2] / ".github" / "workflows" / "release.yml"
MANIFEST = "dcc-mcp-update-manifest-${{ matrix.platform }}.json"
BUNDLE = "dcc-mcp-update-manifest-${{ matrix.platform }}.sigstore.json"


def build_job() -> str:
    text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
    start = text.index("\n  build:\n")
    end = text.index("\n  publish-pypi:\n", start)
    return text[start:end]


class ReleaseAttestationTests(unittest.TestCase):
    def test_build_job_may_mint_github_attestations(self) -> None:
        job = build_job()

        self.assertIn("      id-token: write\n", job)
        self.assertIn("      attestations: write\n", job)

    def test_update_manifest_is_attested_before_the_release_upload(self) -> None:
        job = build_job()
        attest = job.index("uses: actions/attest@")

        self.assertIn(f"subject-path: {MANIFEST}", job[attest:])
        self.assertLess(job.index("Build release archives"), attest)
        self.assertLess(attest, job.index("Upload release assets"))

    def test_detached_bundle_is_released_next_to_the_manifest(self) -> None:
        job = build_job()
        upload = job[job.index("Upload release assets") :]

        self.assertIn('cp "$ATTEST_BUNDLE" "dcc-mcp-update-manifest-${PLATFORM}.sigstore.json"', job)
        self.assertIn(MANIFEST, upload)
        self.assertIn(BUNDLE, upload)


if __name__ == "__main__":
    unittest.main()
