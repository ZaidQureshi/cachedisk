# The website

The project website: a home page, and the guides in `docs/` as web pages.
GitHub Pages publishes it from `main` with `.github/workflows/pages.yml`.

- `build.py` writes the site into `_site/`. The home page is
  `templates/index.html`; each docs page is made from a Markdown file
  (`docs/*.md`, `CHANGELOG.md`, `SECURITY.md`), so the guides are written in
  one place only. The list of docs pages is `DOCS` in `build.py`.
- `templates/`: the page frame (`base.html`), the home page, the docs page
  and the download band. `{{name}}` marks a value that `build.py` fills in.
- `static/`: copied as it is: the stylesheet, the icon and the fonts. The
  icon is the app's (`docs/icon.svg`, drawn by the app's code; the build
  uses that file when it exists); `favicon-32.png` and
  `apple-touch-icon.png` are the app's whole-pixel drawings of it.

The pages use no JavaScript, set no cookies and load nothing from other
sites. They follow the system's light or dark setting.

## Building it

```
python3 -m venv .venv
.venv/bin/pip install --require-hashes --no-deps -r site/requirements.txt
.venv/bin/python site/build.py
python3 -m http.server -d _site 8000     # then open http://localhost:8000
```

## Publishing

Once, in the repository's Settings > Pages, set Source to
**GitHub Actions**. After that, every push to `main` that changes the site
or the docs publishes it; Actions > Website > Run workflow publishes it by
hand.

## Fonts

Inter and JetBrains Mono, the Latin subsets of their variable fonts (from
the Fontsource packages `@fontsource-variable/inter` 5.3.2 and
`@fontsource-variable/jetbrains-mono` 5.3.1), under the SIL Open Font
License 1.1: `static/fonts/OFL-*.txt`.
