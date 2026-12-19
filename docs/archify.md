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

Agent skills must not be committed here. `.gitignore` blocks `.claude/skills/`, and CI fails if any file under it is tracked.
