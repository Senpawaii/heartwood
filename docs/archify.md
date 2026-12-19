# Archify (diagram tool)

Diagrams in `docs/` are made with [Archify](https://github.com/tt-a1i/archify) (Apache-2.0). The source of each diagram is a `*.archify.json` file next to its `.html`.

Archify is **not** stored in this repo. It is installed into each session by the environment's setup script. If it is missing, install it globally:

```
npx -y skills@latest add https://archify.si --skill archify --agent claude-code --global --copy --yes
```

To rebuild `docs/architecture.html` from its source:

```
node ~/.claude/skills/archify/bin/archify.mjs finalize architecture docs/architecture.archify.json docs/architecture.html --quality showcase
```

Installer-managed skills must not be committed here. The forbidden paths live in one place, the `VENDORED_SKILLS` variable in `.github/workflows/ci.yml`. `.gitignore` blocks `.claude/skills/archify/` and `skills-lock.json`, and CI fails if either is tracked. Repo-specific skills of our own are allowed under `.claude/skills/`. If another third-party skill gets installed, add its folder to both lists.

`docs/architecture.html` was built with Archify 3.4.0. It is generated from `docs/architecture.archify.json`. Edit the JSON and rebuild; do not edit the HTML by hand.
