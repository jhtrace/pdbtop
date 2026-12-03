# Packages

When a release is published, `.github/workflows/release.yml` builds the
archives and then runs `publish.yml`, which puts them on each package
manager. `make-packages.sh` writes all the package files from the four
archives, so a change to a package starts there.

| Package manager | Where it goes | Secret |
| --- | --- | --- |
| Scoop | `bucket/pdbtop.json` in this repository | none |
| Homebrew | `Formula/pdbtop.rb` in this repository | none |
| winget | pull request to microsoft/winget-pkgs | `WINGET_TOKEN` |
| Chocolatey | community.chocolatey.org | `CHOCOLATEY_API_KEY` |
| npm | `pdbtop` and one `pdbtop-<os>-<cpu>` package per build | `NPM_TOKEN` |
| crates.io | `pdbtop` crate | `CARGO_REGISTRY_TOKEN` |

A registry whose secret is not set is skipped. The secrets go under
Settings > Secrets and variables > Actions.

- `WINGET_TOKEN`: a classic GitHub token with the `public_repo` scope, from
  an account that has a fork of microsoft/winget-pkgs.
- `CHOCOLATEY_API_KEY`: the API key from your account page on
  community.chocolatey.org.
- `NPM_TOKEN`: a granular access token on npmjs.com with read and write
  access to packages, with "Bypass 2FA" checked.
- `CARGO_REGISTRY_TOKEN`: an API token from crates.io with the
  `publish-new` and `publish-update` scopes.

To publish a release again, for example after adding a secret, run
Actions > Publish packages > Run workflow with the release tag.
