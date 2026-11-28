# Sphinx configuration for agents-runtime. Build: uvx --with myst-parser --with furo sphinx-build -b html docs/source docs/_build/html
project = "agents-runtime"
author = "agents-runtime contributors"
copyright = "2026, agents-runtime contributors"
release = "1.0"
extensions = ["myst_parser", "sphinx.ext.autosectionlabel"]
myst_enable_extensions = ["colon_fence", "deflist", "fieldlist", "tasklist"]
myst_heading_anchors = 3
autosectionlabel_prefix_document = True
source_suffix = {".md": "markdown", ".rst": "restructuredtext"}
exclude_patterns = ["_build"]
html_theme = "furo"
html_title = "agents-runtime"
html_static_path = ["_static"]
html_theme_options = {
    "source_repository": "https://github.com/Umair444/agents-runtime",
    "source_branch": "main",
    "source_directory": "docs/source/",
}
