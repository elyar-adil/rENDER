# Preview 2 Apple Silicon recovery

The standard desktop workflow builds four native platform targets. If the
Apple Silicon runner is unavailable, the manually dispatched
[Preview 2 Apple Silicon recovery](../.github/workflows/desktop-arm-recovery.yml)
workflow uses the alternate standard GitHub-hosted `macos-26` ARM64 runner.

Dispatch the workflow from the current `master` branch with these exact inputs:

- `source_tag`: `v0.1.0-preview.2`
- `source_sha`: `8155b739183acf65dc26187dafb2a9a9e2a4bb60`

It checks the published tag resolves to this commit before checking out the
commit itself. It rejects a different release, branch, source SHA, repository,
or non-native runner. The pinned source supplies the same AVIF setup, packaging
scripts, tests, release binaries, and extracted app icon/native screenshot
smoke checks used for the other Preview 2 packages. It does not publish or
alter a tag or release.

The `rENDER-darwin-arm64` Actions artifact contains the actual package ZIP,
`SHA256SUMS.txt`, native and headless screenshots, `smoke.json`, and
`source-manifest.json` with the verified source tag/commit, package SHA-256,
native runner version, bundled Mach-O minimum OS/build metadata, and smoke
results. Check those fields against the existing Preview 2 release before
uploading the package. The alternate build host is macOS 26; the build
metadata and successful native smoke establish the actual target and test
environment, not compatibility with every older macOS version.

Do not rerun or publish the recovery if the original queued Apple Silicon
job has already completed successfully.
