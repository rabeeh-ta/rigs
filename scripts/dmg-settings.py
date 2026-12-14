# dmgbuild settings for the Rigs installer window. scripts/package-dmg.sh
# passes the app path as -D app=… . dmgbuild writes the window layout itself,
# so packaging needs no Finder scripting (it works on CI runners).
import os

app = defines["app"]  # noqa: F821 (provided by dmgbuild)
name = os.path.basename(app)

format = "UDZO"
files = [app]
symlinks = {"Applications": "/Applications"}
# Labels read "Rigs", not "Rigs.app".
# hide_extensions sets Finder info on the bundle, which fails strict codesign checks.
# hide_extensions = [name]

# background@2x.png next to it is used on Retina screens. Drawn by
# scripts/make-dmg-background.swift; the arrow and the Gatekeeper card line up
# with the icon positions below.
background = "assets/dmg/background.png"
# 560 × 420 pt of content plus Finder's 28 pt title bar.
window_rect = ((200, 120), (560, 448))
default_view = "icon-view"
icon_size = 100
text_size = 13
icon_locations = {name: (150, 172), "Applications": (410, 172)}

show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False
show_icon_preview = False
