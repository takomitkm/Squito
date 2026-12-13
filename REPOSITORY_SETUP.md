# GitHub repository setup

The GitHub connection available to this session can read and write files in existing repositories, but does not expose the GitHub `create repository` operation. The authenticated owner is `takomitkm`; create an empty repository named `Squito` at:

https://github.com/new

Recommended settings:

- Repository name: `Squito`
- Visibility: public (or private if preferred)
- Do not initialize with a README, license, or `.gitignore` (this source archive already contains them)

Then extract this archive and push it:

```powershell
git init -b main
git add .
git commit -m "Initial Squito headless audio player"
git remote add origin https://github.com/takomitkm/Squito.git
git push -u origin main
```

The `Windows build and virtual audio validation` workflow runs on push, pull request, and manual dispatch. Its `Squito-windows-x64` artifact contains the executable, mosquito asset, four rendered WAV test files, `validation.json`, and the `scheduler-simulation.json` report. Push a version tag such as `v0.2.0` to also publish the ZIP as a GitHub Release asset.
