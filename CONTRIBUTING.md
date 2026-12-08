# How to contribute

We'd love to accept your patches and contributions to this project.

## Before you begin

### Sign our Contributor License Agreement

Contributions to this project must be accompanied by a
[Contributor License Agreement](https://cla.developers.google.com/about) (CLA).
You (or your employer) retain the copyright to your contribution; this simply
gives us permission to use and redistribute your contributions as part of the
project.

If you or your current employer have already signed the Google CLA (even if it
was for a different project), you probably don't need to do it again.

Visit <https://cla.developers.google.com/> to see your current agreements or to
sign a new one.

### Review our community guidelines

This project follows
[Google's Open Source Community Guidelines](https://opensource.google/conduct/).

## Contribution process

### Source of truth and code reviews

All submissions, including submissions by project members, require review.
`platform/tools/netsim` (`main`) in the Android source tree is the source of
truth for this repository, and <https://github.com/google/betosim> is a one-way
mirror updated automatically from `platform/tools/netsim` (`main`).

- Mirrored source, build, and doc files: contributors with Android Gerrit access
  submit changes to `platform/tools/netsim` (`main`), and merged changes mirror
  to GitHub automatically. We do not merge GitHub pull requests against mirrored
  files because one-way sync overwrites `main` on GitHub.
- GitHub-only workflow files: files under `.github/` are excluded from the
  mirror and are updated through pull requests on
  <https://github.com/google/betosim>.
- Bug reports and proposals: external users without Android Gerrit access can
  open an issue on <https://github.com/google/betosim/issues>.

### Before submitting

- Install the pre-commit formatting hook (`pre-commit install`; see
  [README.md](README.md#development-setup)).
- Verify code or build changes locally with standalone Bazel
  (`bazel test --config=standalone --test_output=errors //...` on Linux) or
  Cargo (`cd src && cargo test`).
