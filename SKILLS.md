# Skills

Installed with the `skills` CLI (`skills add <owner/repo> --skill <name>`).
Each lives in `.agents/skills/<name>/SKILL.md`, pinned by commit and SHA-256 in
`skills-lock.json`. Review a skill before use: it runs with the agent's full
permissions.

## Installed

| Skill | Source | Why it is here |
|---|---|---|
| `egui` | `gregorycarnegie/egui-agent-skills` | egui/eframe best practices, API renames, immediate-mode pitfalls. Pinned to egui 0.36 — **this repo uses 0.29**, so check version-specific names against `~/.cargo/registry` rather than applying blindly. |
| `egui-ui-design` | `gregorycarnegie/egui-agent-skills` | Layout, visuals, text sizes, accessibility. Relevant to the responsive work; note the constraint that **colour and style must not change**, only layout. |
| `build-appimage-ci` | `AppImageCommunity/AppImagePackaging` | GitHub Actions AppImage packaging: appimagetool checksums, linuxdeploy, FUSE-less runners, publishing to Releases. Directly maps to the `.AppImage` job. |

Sources are pinned to commits in `skills-lock.json`, so a reinstall is
reproducible. `AGENTS.md` and `.freecode-source-ready` are git-ignored, but
`.agents/` and `skills-lock.json` are tracked.

## Considered and not installed

| Skill | Reason |
|---|---|
| `limrun-android-emulator` | Cloud Android emulator driven by an external CLI + `LIM_API_KEY`. Would solve the "no `/dev/kvm`, need foldable screenshots" problem, but it is a third-party service and needs an account and credentials before it does anything. Revisit if Android UI verification becomes blocking. |
| `android/skills@android-jni-security` | Google-authored, but scoped to C/C++ JNI hardening. Our hinge work is Rust `jni` calls; the guidance would be partly applicable at best. |
| `rust-best-practices` | Generic style advice; would fight the existing 108k-line codebase's established conventions. |
| `tauri-*`, `kmp-*`, `unreal-*` | Wrong stack. |

## Adding more

```sh
skills find <query>                  # search
skills use <owner>/<repo>@<skill>    # preview without installing
skills add <owner>/<repo> --skill <name> -y
skills list
```

Prefer few, specific skills. A skill that restates general knowledge costs
context and adds nothing.
