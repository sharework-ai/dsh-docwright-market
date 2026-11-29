#!/usr/bin/env bash
# Download counters (migration 0010): every successfully served tarball
# download counts once — the install.mjs lane, the plugin's install/update
# lanes and the browser buttons all go through /tarballs/{file}. The
# preview flag (the pack detail page's asset gallery) fetches the same
# bytes WITHOUT counting, and the counters surface on the list, detail and
# machine-index read surfaces.

ORG_DL="e2e-org-dl-$(date +%s)$RANDOM"
FIX_DL="$T/fixture-dl.tgz"
sample_archive_as "e2e-dl" "0.1.0" "$FIX_DL"

scenario downloads-count scenario_downloads_count
scenario_downloads_count() {
  init_run
  create_account author || return 1
  seed_admin_profile "$LAST_USER_ID" || return 1
  set_org "$ORG_DL" || return 1
  publish_fixture "$LAST_TOKEN" "$FIX_DL" || return 1

  # A fresh pack starts at zero, on the detail AND the machine index.
  local detail index
  detail="$(curl -sf -m 10 "$MARKET/api/packs/e2e-dl")" || { sc_fail "detail fetch failed"; return 1; }
  assert_contains "$detail" '"downloads":0' "a fresh pack counts zero downloads" || return 1
  index="$(curl -sf -m 10 "$MARKET/api/index")" || { sc_fail "index fetch failed"; return 1; }
  assert_contains "$index" '"downloads":0' "the index projects the zero counter" || return 1

  # Two served downloads count; a preview fetch (asset gallery) does not.
  curl -sf -m 30 "$MARKET/tarballs/e2e-dl-0.1.0.tgz" -o "$T/dl-1.tgz" || { sc_fail "download 1 failed"; return 1; }
  curl -sf -m 30 "$MARKET/tarballs/e2e-dl-0.1.0.tgz" -o "$T/dl-2.tgz" || { sc_fail "download 2 failed"; return 1; }
  curl -sf -m 30 "$MARKET/tarballs/e2e-dl-0.1.0.tgz?preview=1" -o "$T/dl-preview.tgz" \
    || { sc_fail "preview fetch failed"; return 1; }
  detail="$(curl -sf -m 10 "$MARKET/api/packs/e2e-dl")"
  echo "$detail" > "$T/dl-detail.json"
  python3 - "$T/dl-detail.json" <<'PY' || { sc_fail "counters wrong after 2 downloads + 1 preview"; return 1; }
import json, sys
d = json.load(open(sys.argv[1]))
assert d['pack']['downloads'] == 2, f"pack total: {d['pack']['downloads']} != 2"
assert d['versions'][0]['downloads'] == 2, f"version counter: {d['versions'][0]['downloads']} != 2"
PY
  index="$(curl -sf -m 10 "$MARKET/api/index")"
  echo "$index" > "$T/dl-index.json"
  python3 - "$T/dl-index.json" <<'PY' || { sc_fail "index counters wrong"; return 1; }
import json, sys
idx = json.load(open(sys.argv[1]))
pack = next(p for p in idx['packs'] if p['name'] == 'e2e-dl')
assert pack['downloads'] == 2, f"index pack total: {pack['downloads']} != 2"
assert pack['versions'][0]['downloads'] == 2, f"index version counter: {pack['versions'][0]['downloads']} != 2"
PY

  # The REAL consumer lane: install.mjs downloads through the same route,
  # so an install counts exactly one more download.
  node "$M/install.mjs" e2e-dl --market "$MARKET" --into "$T/dl-packs" >/dev/null \
    || { sc_fail "install.mjs failed"; return 1; }
  detail="$(curl -sf -m 10 "$MARKET/api/packs/e2e-dl")"
  assert_contains "$detail" '"downloads":3' "an install counts one more download" || return 1

  # The front-end ships the display helpers (cards + detail page render the
  # counter; the gallery fetch carries the preview flag). app.js carries the
  # formatter + labels; the pages call it per surface.
  local app index packpage
  app="$(curl -sf -m 10 "$MARKET/assets/app.js")" || { sc_fail "app.js fetch failed"; return 1; }
  assert_contains "$app" "fmtCount" "app.js ships the download counter formatter" || return 1
  assert_contains "$app" "downloads: '下载次数'" "app.js carries the zh counter label" || return 1
  index="$(curl -sf -m 10 "$MARKET/index.html")" || { sc_fail "index page fetch failed"; return 1; }
  assert_contains "$index" "fmtCount(s.downloads)" "suite cards render the summed counter" || return 1
  assert_contains "$index" "fmtCount(p.downloads)" "pack cards render the counter" || return 1
  packpage="$(curl -sf -m 10 "$MARKET/pack.html")" || { sc_fail "pack page fetch failed"; return 1; }
  assert_contains "$packpage" "fmtCount(pack.downloads)" "pack detail renders the total counter" || return 1
  assert_contains "$packpage" "?preview=1" "the asset gallery fetches with the preview flag" || return 1
  echo "  downloads count once per served tarball and project everywhere"
}
