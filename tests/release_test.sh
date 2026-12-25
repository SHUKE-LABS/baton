#!/usr/bin/env bash
# Focused tests for scripts/release.sh.

set -euo pipefail
export BASH_ENV=/dev/null

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=../scripts/release.sh
source "${ROOT}/scripts/release.sh"

fail() {
    printf 'FAIL: %s\n' "${1}" >&2
    return 1
}

assert_eq() {
    local expected="${1}" actual="${2}" message="${3:-values differ}"
    [[ "${expected}" == "${actual}" ]] || \
        fail "${message}: expected '${expected}', got '${actual}'"
}

assert_rc_nonzero() {
    local status="${1}"
    (( status != 0 )) || fail "expected a non-zero status"
}

make_fixture() {
    local repo="${1}"

    git -C "${repo}" init -q
    git -C "${repo}" config user.email "release-test@baton.local"
    git -C "${repo}" config user.name "baton release test"
    printf '%s\n' \
        '[package]' \
        'name = "baton"' \
        'version = "0.1.0"' \
        >"${repo}/Cargo.toml"
    printf '%s\n' \
        'version = 4' \
        '' \
        '[[package]]' \
        'name = "baton"' \
        'version = "0.1.0"' \
        'dependencies = []' \
        >"${repo}/Cargo.lock"
    printf '%s\n' \
        "The current blessed release is \`v0.1.0\`." \
        '' \
        'cargo install --git https://github.com/shukebeta/baton --tag v0.1.0 --locked' \
        >"${repo}/README.md"
    git -C "${repo}" add Cargo.toml Cargo.lock README.md
    git -C "${repo}" commit -q -m "chore: release baseline"
    git -C "${repo}" tag v0.1.0
}

make_npm_archive_fixture() {
    local repo="${1}" version="${2}" package_key target _npm_os _npm_cpu archive binary
    local archive_dir staging archive_path source_windows archive_windows

    archive_dir="${repo}/dist"
    mkdir -p "${archive_dir}"
    while IFS='|' read -r package_key target _npm_os _npm_cpu archive binary; do
        staging="${repo}/staging-${package_key}"
        mkdir -p "${staging}"
        if [[ "${binary}" == 'baton' ]]; then
            printf '#!/bin/sh\nprintf "baton %s\\n"\n' "${version}" >"${staging}/${binary}"
            chmod +x "${staging}/${binary}"
        else
            printf 'fake windows baton %s\n' "${version}" >"${staging}/${binary}"
        fi
        archive_path="${archive_dir}/baton-${version}-${target}.${archive}"
        case "${archive}" in
            tar.gz)
                tar -C "${staging}" -czf "${archive_path}" "${binary}"
                ;;
            zip)
                if command -v zip >/dev/null 2>&1; then
                    (cd "${staging}" && zip -q "${archive_path}" "${binary}")
                elif command -v powershell.exe >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1; then
                    source_windows="$(cygpath -w "${staging}/${binary}")"
                    archive_windows="$(cygpath -w "${archive_path}")"
                    powershell.exe -NoProfile -NonInteractive -Command \
                        "Compress-Archive -LiteralPath '${source_windows}' -DestinationPath '${archive_windows}' -Force"
                else
                    printf 'npm archive fixture requires zip or PowerShell Compress-Archive\n' >&2
                    return 1
                fi
                ;;
        esac
        rm -rf "${staging}"
    done < <(release_npm_platform_rows)
}

test_npm_zip_extraction_falls_back_to_powershell() (
    set -euo pipefail
    local repo archive_path extract_dir
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    mkdir -p "${repo}/bin" "${repo}/extract"
    archive_path="${repo}/baton.zip"
    extract_dir="${repo}/extract"
    printf 'fake zip archive\n' >"${archive_path}"

    printf '%s\n' \
        '#!/bin/bash' \
        'set -euo pipefail' \
        '[[ "${1:-}" == "-w" ]]' \
        'printf "%s\\n" "${2:?}"' \
        >"${repo}/bin/cygpath"
    printf '%s\n' \
        '#!/bin/bash' \
        'set -euo pipefail' \
        '[[ "${1:-}" == "-NoProfile" && "${2:-}" == "-NonInteractive" && "${3:-}" == "-Command" ]]' \
        '[[ "${4:-}" == *"Expand-Archive"* && "${4:-}" == *"-LiteralPath"* && "${4:-}" == *"-Force"* && "${4:-}" == *"-ErrorAction Stop"* ]]' \
        '[[ "${4:-}" == *"${POWERSHELL_EXPECTED_ARCHIVE}"* && "${4:-}" == *"${POWERSHELL_EXPECTED_EXTRACT}"* ]]' \
        'printf "fake windows baton\\n" >"${POWERSHELL_EXPECTED_EXTRACT}/baton.exe"' \
        >"${repo}/bin/powershell.exe"
    chmod +x "${repo}/bin/cygpath" "${repo}/bin/powershell.exe"

    (
        PATH="${repo}/bin"
        POWERSHELL_EXPECTED_ARCHIVE="${archive_path}" \
            POWERSHELL_EXPECTED_EXTRACT="${extract_dir}" \
            release_npm_extract_zip "${archive_path}" "${extract_dir}"
    )
    assert_eq "fake windows baton" "$(cat "${extract_dir}/baton.exe")" \
        "ZIP extraction falls back to PowerShell when unzip is unavailable"
)

link_npm_shim_node_modules() {
    local repo="${1}" package_key

    mkdir -p "${repo}/npm-packages/baton/node_modules/@shukelabs"
    for package_key in linux-x64 linux-arm64 darwin-x64 darwin-arm64 win32-x64; do
        mkdir -p "${repo}/npm-packages/baton/node_modules/@shukelabs/baton-${package_key}/bin"
        cp "${repo}/npm-packages/baton-${package_key}/package.json" \
            "${repo}/npm-packages/baton/node_modules/@shukelabs/baton-${package_key}/package.json"
        cp "${repo}/npm-packages/baton-${package_key}/bin/"* \
            "${repo}/npm-packages/baton/node_modules/@shukelabs/baton-${package_key}/bin/"
    done
}

test_npm_platform_matrix_and_staging() (
    set -euo pipefail
    local repo version expected output status host_platform resolved
    local expected_repository_url package_dir manifest_path valid_manifest
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    expected_repository_url='git+https://github.com/SHUKE-LABS/baton.git'

    expected="baton
baton-linux-x64
baton-linux-arm64
baton-darwin-x64
baton-darwin-arm64
baton-win32-x64"
    assert_eq "${expected}" "$(release_npm_package_directories)" \
        "npm package directory matrix"

    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"
    release_npm_validate_package_set "${version}" "${repo}/npm-packages"

    assert_eq '@shukelabs/baton' \
        "$(node -e 'console.log(require(process.argv[1]).name)' "${repo}/npm-packages/baton/package.json")" \
        "root npm package name"
    assert_eq "${version}" \
        "$(node -e 'console.log(require(process.argv[1]).version)' "${repo}/npm-packages/baton-linux-x64/package.json")" \
        "platform npm package version"
    assert_eq "node bin/baton.js install --silent" \
        "$(node -e 'console.log(require(process.argv[1]).scripts.install)' "${repo}/npm-packages/baton/package.json")" \
        "root npm package install lifecycle script"

    while read -r package_dir; do
        manifest_path="${repo}/npm-packages/${package_dir}/package.json"
        assert_eq "${expected_repository_url}" \
            "$(node -e 'console.log(require(process.argv[1]).repository?.url ?? "")' "${manifest_path}")" \
            "${package_dir} repository URL"
    done < <(release_npm_package_directories)

    valid_manifest="${repo}/valid-package.json"
    cp "${repo}/npm-packages/baton/package.json" "${valid_manifest}"
    node -e '
const fs = require("node:fs");
const path = process.argv[1];
const manifest = JSON.parse(fs.readFileSync(path, "utf8"));
delete manifest.repository;
fs.writeFileSync(path, `${JSON.stringify(manifest, null, 2)}\n`);
' "${repo}/npm-packages/baton/package.json"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"

    cp "${valid_manifest}" "${repo}/npm-packages/baton/package.json"
    node -e '
const fs = require("node:fs");
const path = process.argv[1];
const manifest = JSON.parse(fs.readFileSync(path, "utf8"));
manifest.repository.url = "git+https://example.invalid/baton.git";
fs.writeFileSync(path, `${JSON.stringify(manifest, null, 2)}\n`);
' "${repo}/npm-packages/baton/package.json"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    cp "${valid_manifest}" "${repo}/npm-packages/baton/package.json"

    link_npm_shim_node_modules "${repo}"
    host_platform="$(node -p 'process.platform')"
    if [[ "${host_platform}" == 'win32' ]]; then
        # The fixture's baton.exe is intentionally not a PE binary. On Windows
        # verify the shim's real resolver without trying to execute the text
        # placeholder; package staging above still covers the win32-x64 row.
        resolved="$(node - "${repo}/npm-packages/baton/bin/baton.js" <<'NODE'
const path = require('path');
const { resolvePlatformBinary } = require(process.argv[2]);
const result = resolvePlatformBinary('win32', 'x64');
console.log(result.packageName);
console.log(path.basename(result.binaryPath));
NODE
)"
        assert_eq "@shukelabs/baton-win32-x64
baton.exe" "${resolved}" "Windows npm shim resolves win32-x64 binary"
    else
        output="$(BATON_NO_INSTALL_HINT=1 node "${repo}/npm-packages/baton/bin/baton.js" --version)"
        assert_eq "baton ${version}" "${output}" "npm shim forwards to native binary"
    fi

    resolved="$(node - "${repo}/npm-packages/baton/bin/baton.js" <<'NODE'
const { resolvePlatformBinary } = require(process.argv[2]);
const unsupported = [['freebsd', 'x64'], ['linux', 'ppc64']];
for (const [platform, architecture] of unsupported) {
  const expected = `platform not supported (${platform}/${architecture})`;
  try {
    resolvePlatformBinary(platform, architecture);
    process.exit(1);
  } catch (error) {
    if (error.message !== expected) process.exit(1);
    console.log(error.message);
  }
}
NODE
)"
    assert_eq "platform not supported (freebsd/x64)
platform not supported (linux/ppc64)" "${resolved}" \
        "unsupported npm platforms fail clearly"

    printf '%s\n' '{"name":"@shukelabs/baton-linux-x64","version":"0.0.1"}' \
        >"${repo}/npm-packages/baton-linux-x64/package.json"
    status=0
    release_npm_validate_package_set "${version}" "${repo}/npm-packages" >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_npm_pack_checksums() (
    set -euo pipefail
    local repo version package_dir package_name tarball manifest_url expected_repository_url
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    expected_repository_url='git+https://github.com/SHUKE-LABS/baton.git'
    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"

    mkdir -p "${repo}/npm-tarballs"
    while read -r package_dir; do
        (cd "${repo}/npm-packages/${package_dir}" && \
            npm pack --ignore-scripts --pack-destination "${repo}/npm-tarballs" >/dev/null)
    done < <(release_npm_package_directories)
    release_npm_write_checksums "${repo}/npm-tarballs" "${repo}/npm-SHA256SUMS"
    (cd "${repo}/npm-tarballs" && release_sha256_check ../npm-SHA256SUMS)
    assert_eq "6" "$(find "${repo}/npm-tarballs" -maxdepth 1 -type f -name '*.tgz' | wc -l | tr -d ' ')" \
        "one npm tarball per package"

    while read -r package_dir; do
        package_name="$(node -e 'console.log(require(process.argv[1]).name)' "${repo}/npm-packages/${package_dir}/package.json")"
        tarball="${package_name#@}"
        tarball="${tarball//\//-}-${version}.tgz"
        manifest_url="$(tar -xOzf "${repo}/npm-tarballs/${tarball}" package/package.json | \
            node -e 'console.log(JSON.parse(require("node:fs").readFileSync(0, "utf8")).repository.url)')"
        assert_eq "${expected_repository_url}" "${manifest_url}" \
            "${package_dir} tarball repository URL"
    done < <(release_npm_package_directories)
)

test_npm_publish_path_is_unambiguous() (
    set -euo pipefail
    local workflow script publish_line repo version tarball path_expr broken_path_expr status output
    local tarball_dir="npm-tarballs"

    workflow="${ROOT}/.github/workflows/release.yml"
    script="${ROOT}/scripts/release.sh"
    if grep -qE 'NPM_TOKEN|NODE_AUTH_TOKEN' "${workflow}"; then
        fail "release.yml must not reference npm token authentication"
    fi
    grep -qF "publish-npm-packages \"\${RELEASE_TAG#v}\" ${tarball_dir}" "${workflow}" || \
        fail "release.yml must publish through release.sh from ${tarball_dir}"
    if grep -qF 'npm publish' "${workflow}"; then
        fail "release.yml must not call npm publish itself"
    fi
    assert_eq "1" \
        "$(grep -c 'npm publish --access public' "${script}")" \
        "exactly one npm publish invocation in release.sh"

    publish_line="$(grep 'npm publish --access public' "${script}")"
    path_expr="${publish_line#*--ignore-scripts }"
    path_expr="${path_expr%%;*}"
    read -r path_expr <<<"${path_expr}"
    assert_eq '"./${tarball_dir}/${tarball}"' "${path_expr}" \
        "release.sh publishes an unambiguous local path"
    broken_path_expr="$(printf '%s' "${path_expr}" | sed 's#^"\./#"#')"

    # npm resolves a publish/pack argument through the same shorthand-detection
    # stage before any command-specific or registry logic runs, so `npm pack
    # --dry-run` reproduces the exact same misparse as `npm publish` with no
    # network dependency: a bare "npm-tarballs/${tarball}" path is read as
    # GitHub shorthand (repo "npm-tarballs", file "<tarball>") and npm tries a
    # `git ls-remote` instead of reading the local file. This keeps the test
    # fast, offline, and portable (no `timeout`/mock registry needed) while
    # still executing release.sh's real path expression, not a rewritten copy.
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.4.25"
    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"

    mkdir -p "${repo}/npm-tarballs"
    (cd "${repo}/npm-packages/baton" && \
        npm pack --ignore-scripts --pack-destination "${repo}/npm-tarballs" >/dev/null)
    tarball="$(cd "${repo}/npm-tarballs" && ls -1)"

    output="$(cd "${repo}" && eval "GIT_SSH_COMMAND=false npm pack --dry-run --ignore-scripts ${path_expr}" 2>&1)" || true
    if grep -qF 'ls-remote' <<<"${output}"; then
        fail "release.sh's real path expression must not be parsed as GitHub shorthand: ${output}"
    fi
    if grep -qF 'ENOENT' <<<"${output}"; then
        fail "release.sh's real path expression must resolve to the real fixture tarball: ${output}"
    fi

    status=0
    output="$(cd "${repo}" && eval "GIT_SSH_COMMAND=false npm pack --dry-run --ignore-scripts ${broken_path_expr}" 2>&1)" || status="$?"
    assert_eq "128" "${status}" \
        "negative control: dropping the ./ prefix still reproduces the git-shorthand failure"
    grep -qF 'ls-remote' <<<"${output}" || \
        fail "negative control must show the ls-remote shorthand signature: ${output}"
)

# A fake registry and an npm stub that share one event log. Each file in
# <repo>/plan configures a package: a number is how many 404s it answers after
# npm accepted it, "never" keeps it at 404, "error" always answers 500, and
# "reject" makes the stub refuse the publish. No file means 0. A file in
# <repo>/accepted marks a version npm already accepted; like npm, the stub
# refuses to publish it again.
start_fake_npm() {
    local repo="${1}" package

    mkdir -p "${repo}/plan" "${repo}/accepted" "${repo}/bin" "${repo}/npm-tarballs"
    : >"${repo}/events"
    for package in "${NPM_PLATFORMS[@]}" baton; do
        : >"${repo}/npm-tarballs/shukelabs-${package}-1.2.3.tgz"
    done

    cat >"${repo}/bin/npm" <<'STUB'
#!/usr/bin/env bash
for tarball in "$@"; do :; done
package="${tarball##*/shukelabs-}"
package="${package%-1.2.3.tgz}"
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ ! -f "${tarball}" || -e "${root}/accepted/${package}" ]] || \
    grep -qs reject "${root}/plan/${package}"; then
    echo "refused ${package}" >>"${root}/events"
    exit 1
fi
: >"${root}/accepted/${package}"
echo "publish ${package}" >>"${root}/events"
echo "$*" >>"${root}/publish-args"
STUB
    chmod +x "${repo}/bin/npm"

    cat >"${repo}/registry.js" <<'NODE'
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const root = process.argv[2];
const notFoundCount = {};
const server = http.createServer((request, response) => {
  const match = /^\/@shukelabs\/([^/]+)\/1\.2\.3$/.exec(request.url);
  let status = 404;
  if (match) {
    const name = match[1];
    const planPath = path.join(root, 'plan', name);
    const plan = fs.existsSync(planPath) ? fs.readFileSync(planPath, 'utf8').trim() : '0';
    if (plan === 'error') {
      status = 500;
    } else if (plan !== 'never' && fs.existsSync(path.join(root, 'accepted', name))) {
      notFoundCount[name] = (notFoundCount[name] || 0) + 1;
      if (notFoundCount[name] > (Number(plan) || 0)) status = 200;
    }
    fs.appendFileSync(path.join(root, 'events'), `${status} ${name}\n`);
  }
  response.writeHead(status);
  response.end();
});
server.listen(0, '127.0.0.1', () => {
  fs.writeFileSync(path.join(root, 'port.tmp'), String(server.address().port));
  fs.renameSync(path.join(root, 'port.tmp'), path.join(root, 'port'));
});
setTimeout(() => process.exit(1), 120000);
NODE
    run_fake_registry "${repo}"
}

# Start <repo>/registry.js and wait until it has written its port.
run_fake_registry() {
    local repo="${1}" waited=0

    node "${repo}/registry.js" "${repo}" >/dev/null 2>&1 &
    FAKE_NPM_PID="$!"
    while [[ ! -s "${repo}/port" ]]; do
        (( waited < 150 )) || fail "fake registry did not start"
        waited=$(( waited + 1 ))
        sleep 0.1
    done
}

stop_fake_npm() {
    kill "${FAKE_NPM_PID}" 2>/dev/null || true
    wait "${FAKE_NPM_PID}" 2>/dev/null || true
    rm -rf "${1}"
}

# Run the publish command against the fake; output goes to <repo>/output.
run_fake_npm_publish() {
    local repo="${1}" attempt="${2}" limit="${3}" dist_tag="${4:-}"

    (cd "${repo}" && PATH="${repo}/bin:${PATH}" \
        GITHUB_RUN_ATTEMPT="${attempt}" \
        BATON_NPM_REGISTRY="http://127.0.0.1:$(cat "${repo}/port")" \
        BATON_NPM_POLL_INTERVAL=0.1 BATON_NPM_WAIT_LIMIT="${limit}" \
        NO_PROXY=127.0.0.1 no_proxy=127.0.0.1 \
        bash "${ROOT}/scripts/release.sh" publish-npm-packages 1.2.3 npm-tarballs "${dist_tag}") \
        >"${repo}/output" 2>&1
}

fake_npm_event_count() {
    grep -cxF -- "${2}" "${1}/events" || true
}

NPM_PLATFORMS=(baton-linux-x64 baton-linux-arm64 baton-darwin-x64 baton-darwin-arm64 baton-win32-x64)

test_npm_publish_root_waits_for_every_platform() (
    set -euo pipefail
    local repo package before
    repo="$(mktemp -d)"
    start_fake_npm "${repo}"
    trap 'stop_fake_npm "${repo}"' EXIT
    echo 3 >"${repo}/plan/baton-darwin-arm64"
    echo 1 >"${repo}/plan/baton-linux-x64"

    run_fake_npm_publish "${repo}" 1 30 || fail "publish failed: $(cat "${repo}/output")"
    assert_eq "1" "$(fake_npm_event_count "${repo}" 'publish baton')" "root published once"
    before="$(sed '/^publish baton$/,$d' "${repo}/events")"
    grep -qxF '404 baton-darwin-arm64' <<<"${before#*publish baton-win32-x64}" || \
        fail "the registry must answer 404 during the wait"
    for package in "${NPM_PLATFORMS[@]}"; do
        grep -qxF "200 ${package}" <<<"${before}" || \
            fail "root published before npm served ${package}"
    done
)

test_npm_publish_stops_at_the_limit() (
    set -euo pipefail
    local repo status=0
    repo="$(mktemp -d)"
    start_fake_npm "${repo}"
    trap 'stop_fake_npm "${repo}"' EXIT
    echo never >"${repo}/plan/baton-win32-x64"

    run_fake_npm_publish "${repo}" 1 1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "::error::npm does not serve these packages at 1.2.3 within the limit: @shukelabs/baton-win32-x64" \
        "$(grep '^::error::' "${repo}/output")" "only the missing package is named"
    assert_eq "0" "$(fake_npm_event_count "${repo}" 'publish baton')" "root not published"
)

test_npm_publish_rerun_finishes_a_partial_publish() (
    set -euo pipefail
    local repo
    repo="$(mktemp -d)"
    start_fake_npm "${repo}"
    trap 'stop_fake_npm "${repo}"' EXIT
    : >"${repo}/accepted/baton-linux-x64"
    : >"${repo}/accepted/baton-darwin-x64"
    # Accepted by the earlier attempt, but not served until after the publish.
    : >"${repo}/accepted/baton-linux-arm64"
    echo 2 >"${repo}/plan/baton-linux-arm64"

    run_fake_npm_publish "${repo}" 2 30 || fail "rerun failed: $(cat "${repo}/output")"
    assert_eq "refused baton-linux-arm64
publish baton-darwin-arm64
publish baton-win32-x64
publish baton" "$(grep -E '^(publish|refused) ' "${repo}/events")" \
        "rerun publishes only what npm does not serve"
    grep -qxF '200 baton-linux-arm64' <<<"$(sed '/^publish baton$/,$d' "${repo}/events")" || \
        fail "root published before npm served the package accepted earlier"
)

test_npm_publish_rerun_accepts_a_root_published_earlier() (
    set -euo pipefail
    local repo package
    repo="$(mktemp -d)"
    start_fake_npm "${repo}"
    trap 'stop_fake_npm "${repo}"' EXIT
    for package in "${NPM_PLATFORMS[@]}" baton; do
        : >"${repo}/accepted/${package}"
    done
    echo 2 >"${repo}/plan/baton"

    run_fake_npm_publish "${repo}" 2 30 || fail "rerun failed: $(cat "${repo}/output")"
    assert_eq "refused baton" "$(grep -E '^(publish|refused) ' "${repo}/events")" \
        "only the unserved root is tried"
    assert_eq "200 baton" "$(tail -n1 "${repo}/events")" "the registry confirms the root"
)

test_npm_publish_failures_are_not_success() (
    set -euo pipefail
    local repo case_name attempt limit package plan message status
    # A first attempt fails at once; its long limit would show up as a hang.
    while IFS='|' read -r case_name attempt limit package plan message; do
        status=0
        repo="$(mktemp -d)"
        start_fake_npm "${repo}"
        trap 'stop_fake_npm "${repo}"' EXIT
        echo "${plan}" >"${repo}/plan/${package}"
        run_fake_npm_publish "${repo}" "${attempt}" "${limit}" || status="$?"
        (( status != 0 )) || fail "${case_name}: expected a non-zero status"
        grep '^::error::' "${repo}/output" | grep -F "${message}" | \
            grep -qE "@shukelabs/${package}(@|\$)" || \
            fail "${case_name}: unexpected output: $(cat "${repo}/output")"
        assert_eq "0" "$(fake_npm_event_count "${repo}" 'publish baton')" \
            "${case_name}: root not published"
        stop_fake_npm "${repo}"
        trap - EXIT
    done <<'CASES'
first attempt, platform refused|1|600|baton-linux-x64|reject|npm publish failed
first attempt, root refused|1|600|baton|reject|npm publish failed
rerun, platform refused|2|1|baton-linux-x64|reject|within the limit
rerun, root refused|2|1|baton|reject|within the limit
registry error|1|600|baton-linux-x64|error|could not determine
CASES
)

test_npm_publish_dist_tag() (
    set -euo pipefail
    local repo dist_tag flags package expected
    for dist_tag in '' beta; do
        repo="$(mktemp -d)"
        start_fake_npm "${repo}"
        trap 'stop_fake_npm "${repo}"' EXIT
        flags="--access public${dist_tag:+ --tag ${dist_tag}} --ignore-scripts"
        expected=""
        for package in "${NPM_PLATFORMS[@]}" baton; do
            expected+="publish ${flags} ./npm-tarballs/shukelabs-${package}-1.2.3.tgz"$'\n'
        done
        run_fake_npm_publish "${repo}" 1 30 "${dist_tag}" || \
            fail "publish failed: $(cat "${repo}/output")"
        assert_eq "${expected%$'\n'}" "$(cat "${repo}/publish-args")" \
            "npm arguments with dist-tag '${dist_tag}'"
        stop_fake_npm "${repo}"
        trap - EXIT
    done
)

# A fake registry with npm and gh stubs for promotions. <repo>/npm holds one
# "<package>@<version>" per served package version, <repo>/broken the versions
# whose lookup answers 500, <repo>/npm-latest the "latest" dist-tag, and
# <repo>/releases one "<draft> <tag>" per GitHub Release. The stubs log every
# call that would change something to <repo>/changes and refuse all but the two
# a promotion may make.
start_fake_promotion() {
    local repo="${1}" version package

    mkdir -p "${repo}/bin"
    : >"${repo}/changes"
    : >"${repo}/broken"
    for version in 1.9.0 1.10.0 1.11.0; do
        for package in "${NPM_PLATFORMS[@]}" baton; do
            printf '%s@%s\n' "${package}" "${version}"
        done
    done >"${repo}/npm"
    # Listed out of order, and 1.9.0 sorts after 1.10.0 as plain text.
    printf '%s\n' 'false v1.9.0' 'false v1.11.0' 'false nightly' 'false v1.10.0' \
        >"${repo}/releases"
    echo 1.9.0 >"${repo}/npm-latest"
    echo v1.9.0 >"${repo}/github-latest"

    cat >"${repo}/bin/npm" <<'STUB'
#!/usr/bin/env bash
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
echo "npm $*" >>"${root}/changes"
[[ "$1 $2" == 'dist-tag add' ]]
STUB
    cat >"${repo}/bin/gh" <<'STUB'
#!/usr/bin/env bash
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
case "$*" in
    'api --paginate repos/owner/repo/releases?per_page=100 --jq '*) cat "${root}/releases" ;;
    'api repos/owner/repo/releases/latest --jq .tag_name') cat "${root}/github-latest" ;;
    *)
        echo "gh $*" >>"${root}/changes"
        [[ "$1 $2" == 'release edit' ]]
        ;;
esac
STUB
    chmod +x "${repo}/bin/npm" "${repo}/bin/gh"

    cat >"${repo}/registry.js" <<'NODE'
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const root = process.argv[2];
const lines = (name) => fs.readFileSync(path.join(root, name), 'utf8').split('\n');
const server = http.createServer((request, response) => {
  const match = /^\/@shukelabs\/([^/]+)\/([^/]+)$/.exec(request.url);
  let status = 404;
  let body = '';
  if (request.url === '/-/package/@shukelabs/baton/dist-tags') {
    const latest = lines('npm-latest')[0];
    if (latest) {
      status = 200;
      body = JSON.stringify({ beta: '9.9.9', latest });
    }
  } else if (match && lines('broken').includes(match[2])) {
    status = 500;
  } else if (match && lines('npm').includes(`${match[1]}@${match[2]}`)) {
    status = 200;
  }
  response.writeHead(status);
  response.end(body);
});
server.listen(0, '127.0.0.1', () => {
  fs.writeFileSync(path.join(root, 'port.tmp'), String(server.address().port));
  fs.renameSync(path.join(root, 'port.tmp'), path.join(root, 'port'));
});
setTimeout(() => process.exit(1), 120000);
NODE
    run_fake_registry "${repo}"
}

run_fake_promotion() {
    local repo="${1}"
    shift

    PATH="${repo}/bin:${PATH}" GITHUB_REPOSITORY=owner/repo \
        BATON_NPM_REGISTRY="http://127.0.0.1:$(cat "${repo}/port")" \
        BATON_NPM_POLL_INTERVAL=0.1 NO_PROXY=127.0.0.1 no_proxy=127.0.0.1 \
        bash "${ROOT}/scripts/release.sh" promote "$@" >"${repo}/output" 2>&1
}

NPM_PROMOTE='npm dist-tag add @shukelabs/baton@%s latest'
GITHUB_PROMOTE='gh release edit v%s --repo owner/repo --prerelease=false --latest'

# Each case edits the fixture, then names the version promoted on each side;
# "-" means that side is not touched.
test_promote_selects_the_version() (
    set -euo pipefail
    local repo case_name setup requested npm_version github_version expected
    while IFS='|' read -r case_name setup requested npm_version github_version; do
        repo="$(mktemp -d)"
        start_fake_promotion "${repo}"
        trap 'stop_fake_npm "${repo}"' EXIT
        (cd "${repo}" && eval "${setup}")
        run_fake_promotion "${repo}" "${requested}" || \
            fail "${case_name}: promotion failed: $(cat "${repo}/output")"
        expected=""
        # shellcheck disable=SC2059
        [[ "${npm_version}" == '-' ]] || \
            expected+="$(printf "${NPM_PROMOTE}" "${npm_version}")"$'\n'
        # shellcheck disable=SC2059
        [[ "${github_version}" == '-' ]] || \
            expected+="$(printf "${GITHUB_PROMOTE}" "${github_version}")"$'\n'
        assert_eq "${expected%$'\n'}" "$(cat "${repo}/changes")" "${case_name}"
        stop_fake_npm "${repo}"
        trap - EXIT
    done <<'CASES'
newest complete|:||1.11.0|1.11.0
newest lacks a platform package|sed -i.bak /baton-win32-x64@1.11.0/d npm||1.10.0|1.10.0
newest lacks the root|sed -i.bak /^baton@1.11.0/d npm||1.10.0|1.10.0
newest release is a draft|echo "true v1.12.0" >>releases; sed s/1.11.0/1.12.0/ npm >more; cat more >>npm||1.11.0|1.11.0
already latest|echo 1.11.0 >npm-latest; echo v1.11.0 >github-latest||-|-
npm moved, GitHub did not|echo 1.11.0 >npm-latest||-|1.11.0
GitHub moved, npm did not|echo v1.11.0 >github-latest||1.11.0|-
named version|:|1.10.0|1.10.0|1.10.0
named version with a v|:|v1.10.0|1.10.0|1.10.0
named version older than latest|echo 1.11.0 >npm-latest; echo v1.11.0 >github-latest|1.9.0|1.9.0|1.9.0
CASES
)

test_promote_failures_change_nothing() (
    set -euo pipefail
    local repo case_name setup requested message status
    while IFS='|' read -r case_name setup requested message; do
        repo="$(mktemp -d)"
        start_fake_promotion "${repo}"
        trap 'stop_fake_npm "${repo}"' EXIT
        (cd "${repo}" && eval "${setup}")
        status=0
        run_fake_promotion "${repo}" "${requested}" || status="$?"
        (( status != 0 )) || fail "${case_name}: expected a non-zero status"
        grep -qF -- "${message}" "${repo}/output" || \
            fail "${case_name}: unexpected output: $(cat "${repo}/output")"
        assert_eq "" "$(cat "${repo}/changes")" "${case_name}: nothing changed"
        stop_fake_npm "${repo}"
        trap - EXIT
    done <<'CASES'
unclear answer for the newest|echo 1.11.0 >broken||could not determine whether npm serves
unclear npm latest|: >npm-latest||could not determine the npm latest version
unclear GitHub latest|rm github-latest||could not determine the latest GitHub Release
GitHub latest is empty|: >github-latest||could not determine the latest GitHub Release
GitHub latest is null|echo null >github-latest||could not determine the latest GitHub Release
GitHub latest is malformed|echo v1.9 >github-latest||could not determine the latest GitHub Release
release listing fails|rm releases||could not list the GitHub Releases
nothing complete|: >npm||no complete version to promote
named version is incomplete|sed -i.bak /baton-linux-x64@1.10.0/d npm|1.10.0|no complete version to promote
named version is a draft|echo "true v1.12.0" >>releases|1.12.0|v1.12.0 has no published GitHub Release
named version is unknown|:|7.7.7|v7.7.7 has no published GitHub Release
named version is malformed|:|1.10|invalid version
CASES
)

# Print one job of release.yml, without comments.
release_workflow_job() {
    awk -v job="  ${1}:" '
        /^  [a-z]/ { inside = ($0 == job) }
        inside && !/^ *#/
    ' "${ROOT}/.github/workflows/release.yml"
}

# Run the workflow's own release step with a gh stub, for both values that
# RELEASE_CHANNELS can give NPM_DIST_TAG.
test_release_workflow_channels() (
    set -euo pipefail
    local publish repo dist_tag prerelease assets
    publish="$(release_workflow_job publish)"
    grep -qxF "      NPM_DIST_TAG: \${{ vars.RELEASE_CHANNELS == 'true' && 'beta' || '' }}" \
        <<<"${publish}" || fail "only RELEASE_CHANNELS=true may select the beta dist-tag"
    grep -qxF '          bash scripts/release.sh publish-npm-packages "${RELEASE_TAG#v}" npm-tarballs "${NPM_DIST_TAG}"' \
        <<<"${publish}" || fail "the npm publish must get the dist-tag"

    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    mkdir "${repo}/bin"
    printf '%s\n' '#!/usr/bin/env bash' 'echo "gh $*" >>"${GH_LOG}"' >"${repo}/bin/gh"
    chmod +x "${repo}/bin/gh"
    awk '
        /^      - name: / { step = ($0 == "      - name: Stage and publish release"); run = 0 }
        run { sub(/^          /, ""); print }
        step && /^        run: \|$/ { run = 1 }
    ' <<<"${publish}" >"${repo}/step.sh"
    grep -qF 'gh release create' "${repo}/step.sh" || fail "release step not found"

    assets='SHA256SUMS npm-SHA256SUMS'
    assets+=' dist/baton-1.2.3-x86_64-unknown-linux-gnu.tar.gz'
    assets+=' dist/baton-1.2.3-aarch64-unknown-linux-gnu.tar.gz'
    assets+=' dist/baton-1.2.3-x86_64-apple-darwin.tar.gz'
    assets+=' dist/baton-1.2.3-aarch64-apple-darwin.tar.gz'
    assets+=' dist/baton-1.2.3-x86_64-pc-windows-msvc.zip'
    while IFS='|' read -r dist_tag prerelease; do
        PATH="${repo}/bin:${PATH}" GH_LOG="${repo}/log${dist_tag}" NPM_DIST_TAG="${dist_tag}" \
            RELEASE_TAG=v1.2.3 GITHUB_REPOSITORY=owner/repo bash "${repo}/step.sh"
        assert_eq "gh release create v1.2.3 --repo owner/repo --verify-tag --draft${prerelease} --title Baton v1.2.3 --notes-file release-notes/release-notes.md ${assets}
gh release edit v1.2.3 --repo owner/repo --draft=false" \
            "$(cat "${repo}/log${dist_tag}")" "gh calls with dist-tag '${dist_tag}'"
    done <<'CASES'
|
beta| --prerelease
CASES
)

test_release_workflow_promotion_never_builds() (
    set -euo pipefail
    local job promote
    grep -qxF "    if: github.event_name == 'push'" <<<"$(release_workflow_job tag)" || \
        fail "the tag job must run only for a push"
    # GitHub skips a job whose needed job was skipped, unless it has its own if.
    grep -qxF '    needs: tag' <<<"$(release_workflow_job build)" || fail "build must need tag"
    grep -qxF '    needs: [tag, build]' <<<"$(release_workflow_job publish)" || \
        fail "publish must need tag and build"
    for job in build publish; do
        if grep -q '^    if:' <<<"$(release_workflow_job "${job}")"; then
            fail "${job} must not override the skipped tag job"
        fi
    done

    promote="$(release_workflow_job promote)"
    grep -qxF "    if: github.event_name != 'push' && vars.RELEASE_CHANNELS == 'true'" \
        <<<"${promote}" || fail "promote must be armed and must not run for a push"
    assert_eq '        run: bash scripts/release.sh promote "${PROMOTE_VERSION}"' \
        "$(grep -F 'release.sh' <<<"${promote}")" "promote runs only the promote command"
    if grep -qE 'needs:|git |cargo|npm publish|gh release' <<<"${promote}"; then
        fail "promote must not tag, build or publish"
    fi
    grep -qxF "  group: release-\${{ github.event_name == 'push' && github.ref_name || 'promote' }}" \
        "${ROOT}/.github/workflows/release.yml" || \
        fail "promotions need their own concurrency group"
)

test_npm_install_verb() (
    set -euo pipefail
    local repo version shim host_platform expected_version prefix status output before after
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.6.0"
    host_platform="$(node -p 'process.platform')"

    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"
    link_npm_shim_node_modules "${repo}"
    shim="${repo}/npm-packages/baton/bin/baton.js"
    expected_version="baton ${version}"

    # The win32 install path is a pure no-op regardless of host platform.
    output="$(node - "${shim}" "${repo}/winprefix" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
console.log(installNativeBinary([], { platform: 'win32', homeDir: process.argv[3] }));
NODE
)"
    assert_eq "0" "$(printf '%s\n' "${output}" | tail -n1)" "win32 install returns success"
    if [[ -e "${repo}/winprefix" ]]; then
        fail "win32 install must not touch the filesystem"
    fi

    if [[ "${host_platform}" == 'win32' ]]; then
        return 0
    fi

    prefix="${repo}/prefix"
    node - "${shim}" "${prefix}" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--prefix', process.argv[3]]));
NODE
    assert_eq "${expected_version}" "$("${prefix}/baton" --version)" \
        "install copies the native binary to --prefix"

    before="$(stat -c '%Y' "${prefix}/baton" 2>/dev/null || stat -f '%m' "${prefix}/baton")"
    sleep 1
    node - "${shim}" "${prefix}" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--prefix', process.argv[3]]));
NODE
    after="$(stat -c '%Y' "${prefix}/baton" 2>/dev/null || stat -f '%m' "${prefix}/baton")"
    assert_eq "${before}" "${after}" "same-version re-install is a no-op"

    printf '#!/bin/sh\nprintf "baton 0.0.1\\n"\n' >"${prefix}/baton"
    chmod +x "${prefix}/baton"
    node - "${shim}" "${prefix}" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--prefix', process.argv[3]]));
NODE
    assert_eq "${expected_version}" "$("${prefix}/baton" --version)" \
        "version-mismatched destination is replaced"

    rm -rf "${repo}/silent-prefix"
    env -u npm_config_global node - "${shim}" "${repo}/silent-prefix" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--silent', '--prefix', process.argv[3]]));
NODE
    [[ -e "${repo}/silent-prefix/baton" ]] && \
        fail "silent install without npm_config_global must not write"

    npm_config_global=true node - "${shim}" "${repo}/silent-prefix" <<'NODE'
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--silent', '--prefix', process.argv[3]]));
NODE
    assert_eq "${expected_version}" "$("${repo}/silent-prefix/baton" --version)" \
        "silent install with npm_config_global=true writes the binary"

    if [[ "$(id -u)" != "0" ]]; then
        mkdir -p "${repo}/denied"
        chmod 000 "${repo}/denied"
        status=0
        node - "${shim}" "${repo}/denied/sub" >"${repo}/denied-output" 2>&1 <<'NODE' || status="$?"
const { installNativeBinary } = require(process.argv[2]);
process.exit(installNativeBinary(['--prefix', process.argv[3]]));
NODE
        chmod 700 "${repo}/denied"
        assert_rc_nonzero "${status}"
        grep -q 'sudo' "${repo}/denied-output" || fail "EACCES message mentions sudo"
    fi
)

test_npm_install_over_running_binary() (
    set -euo pipefail
    local repo version shim prefix service_pid failure code status
    repo="$(mktemp -d)"
    service_pid=""
    trap '[[ -z "${service_pid}" ]] || kill "${service_pid}" 2>/dev/null || true; rm -rf "${repo}"' EXIT
    version="0.6.0"

    if [[ "$(node -p 'process.platform')" == 'win32' ]]; then
        return 0
    fi

    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"
    link_npm_shim_node_modules "${repo}"
    shim="${repo}/npm-packages/baton/bin/baton.js"
    prefix="${repo}/prefix"
    mkdir -p "${prefix}"

    # A script would not do: only a running native executable is write-protected.
    # Bash is one that does not care what its file is called.
    cp "$(command -v bash)" "${prefix}/baton"
    mkfifo "${repo}/request"
    # shellcheck disable=SC2016 # expanded by the copied bash
    "${prefix}/baton" -c ': >"$1"; read -r line; printf "%s" "${line}" >"$2"' \
        baton "${repo}/ready" "${repo}/reply" <>"${repo}/request" &
    service_pid="$!"
    for _ in {1..100}; do
        [[ -e "${repo}/ready" ]] && break
        sleep 0.1
    done
    [[ -e "${repo}/ready" ]] || fail "the old binary did not start"

    node "${shim}" install --prefix "${prefix}"
    assert_eq "baton ${version}" "$("${prefix}/baton" --version)" \
        "install replaces a running binary"
    assert_eq "baton" "$(ls -A "${prefix}")" "a successful install leaves no temporary file"

    kill -0 "${service_pid}" || fail "the old process must survive the install"
    printf 'still here\n' >"${repo}/request"
    wait "${service_pid}"
    service_pid=""
    assert_eq "still here" "$(cat "${repo}/reply")" "the old process keeps working"

    for failure in copyFileSync:ENOSPC renameSync:EACCES; do
        code="${failure#*:}"
        printf '#!/bin/sh\nprintf "baton 0.0.1\\n"\n' >"${prefix}/baton"
        chmod +x "${prefix}/baton"
        status=0
        node - "${shim}" "${prefix}" "${failure%:*}" "${code}" \
            >"${repo}/failed-output" 2>&1 <<'NODE' || status="$?"
const fs = require('fs');
const [shim, prefix, method, code] = process.argv.slice(2);
fs[method] = (source, dest) => {
  // A copy that fails part-way leaves a truncated file at its destination.
  if (method === 'copyFileSync') fs.writeFileSync(dest, 'partial');
  throw Object.assign(new Error(`${code}: injected`), { code });
};
process.exit(require(shim).installNativeBinary(['--prefix', prefix]));
NODE
        assert_eq "1" "${status}" "install reports a failed ${failure}"
        assert_eq "baton 0.0.1" "$("${prefix}/baton" --version)" \
            "the previous binary survives a failed ${failure}"
        assert_eq "baton" "$(ls -A "${prefix}")" "a failed ${failure} leaves no temporary file"
        if [[ "${code}" == 'EACCES' ]]; then
            grep -q 'sudo' "${repo}/failed-output" || fail "EACCES message mentions sudo"
        else
            grep -q "${code}: injected" "${repo}/failed-output" || \
                fail "a failed ${failure} reports its cause"
        fi
    done
)

test_npm_install_hint() (
    set -euo pipefail
    local repo version shim home_dir host_platform expected_version marker output dest
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    version="0.6.0"
    host_platform="$(node -p 'process.platform')"

    make_npm_archive_fixture "${repo}" "${version}"
    release_npm_stage_packages "${version}" "${repo}/dist" "${repo}/npm-packages"
    link_npm_shim_node_modules "${repo}"
    shim="${repo}/npm-packages/baton/bin/baton.js"
    expected_version="baton ${version}"
    home_dir="${repo}/home"
    mkdir -p "${home_dir}"
    marker="${home_dir}/.local/state/baton/npm-install-hint"

    # win32 hint path is always silent and never touches the marker.
    output="$(node - "${shim}" "${home_dir}" <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ platform: 'win32', homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "win32 hint path is silent"
    if [[ -e "${marker}" ]]; then
        fail "win32 hint path must not write a marker"
    fi

    rm -f "${marker}"
    output="$(BATON_NO_INSTALL_HINT=1 node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "BATON_NO_INSTALL_HINT silences the hint"
    if [[ -e "${marker}" ]]; then
        fail "BATON_NO_INSTALL_HINT must not write a marker"
    fi

    # The remaining assertions exercise the real (non-win32) resolution path
    # via the default process.platform, so they only apply off Windows.
    if [[ "${host_platform}" == 'win32' ]]; then
        return 0
    fi

    rm -f "${marker}"
    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq 'hint: run "baton install" to put the native binary in ~/.local/bin' "${output}" \
        "missing native binary prints the hint once"
    assert_eq "${expected_version}" "$(cat "${marker}")" "hint marker records the expected version"

    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "repeat invocation at the same expected version stays silent"

    # Bump the resolved platform package's own version (not just the marker)
    # so this exercises a real regression in package-version re-arming.
    node - "${shim}" <<'NODE'
const fs = require('fs');
const path = require('path');
const { resolvePlatformBinary } = require(process.argv[2]);
const resolved = resolvePlatformBinary();
const pkgPath = require.resolve(`${resolved.packageName}/package.json`, { paths: [path.dirname(process.argv[2])] });
const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
pkg.version = '0.6.1';
fs.writeFileSync(pkgPath, JSON.stringify(pkg, null, 2));
NODE
    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq 'hint: run "baton install" to put the native binary in ~/.local/bin' "${output}" \
        "a bumped package version re-arms the hint"
    assert_eq "baton 0.6.1" "$(cat "${marker}")" "hint marker tracks the bumped package version"

    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "repeat invocation at the bumped version stays silent"

    # Restore the resolved platform package's version for the remaining assertions.
    node - "${shim}" <<'NODE'
const fs = require('fs');
const path = require('path');
const { resolvePlatformBinary } = require(process.argv[2]);
const resolved = resolvePlatformBinary();
const pkgPath = require.resolve(`${resolved.packageName}/package.json`, { paths: [path.dirname(process.argv[2])] });
const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
pkg.version = '0.6.0';
fs.writeFileSync(pkgPath, JSON.stringify(pkg, null, 2));
NODE

    # A stale (version-mismatched) executable already at the default
    # destination must still trigger the hint once, then be throttled.
    dest="${home_dir}/.local/bin/baton"
    mkdir -p "$(dirname "${dest}")"
    printf '#!/bin/sh\nprintf "baton 0.0.1\\n"\n' >"${dest}"
    chmod +x "${dest}"
    rm -f "${marker}"
    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq 'hint: run "baton install" to put the native binary in ~/.local/bin' "${output}" \
        "a stale installed binary prints the hint once"
    assert_eq "${expected_version}" "$(cat "${marker}")" "hint marker records the expected version for a stale binary"

    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "repeat invocation against the same stale binary stays silent"

    rm -f "${dest}" "${marker}"
    node - "${shim}" "${home_dir}" <<'NODE'
const fs = require('fs');
const path = require('path');
const { resolvePlatformBinary } = require(process.argv[2]);
const resolved = resolvePlatformBinary();
const dest = path.join(process.argv[3], '.local', 'bin', 'baton');
fs.mkdirSync(path.dirname(dest), { recursive: true });
fs.copyFileSync(fs.realpathSync(resolved.binaryPath), dest);
fs.chmodSync(dest, 0o755);
NODE
    output="$(node - "${shim}" "${home_dir}" 2>&1 <<'NODE'
const { maybePrintInstallHint } = require(process.argv[2]);
maybePrintInstallHint({ homeDir: process.argv[3] });
NODE
)"
    assert_eq "" "${output}" "a matching installed binary stays silent"
    if [[ -e "${marker}" ]]; then
        fail "a matching installed binary must not write a marker"
    fi
)

test_next_version_baseline_and_empty_repo() (
    set -euo pipefail
    assert_eq "0.2.0" "$(release_next_version v0.1.0 minor)" \
        "feature bump from v0.1.0"
    assert_eq "v0.1.0" "$(release_next_tag "" minor)" \
        "first feature release"
    assert_eq "v0.0.1" "$(release_next_tag "" patch)" \
        "first patch release"
)

test_next_version_mid_range_and_boundaries() (
    set -euo pipefail
    assert_eq "v1.4.0" "$(release_next_tag v1.3.7 minor)" \
        "mid-range feature bump"
    assert_eq "v1.0.0" "$(release_next_tag v0.99.7 minor)" \
        "first major carry"
    assert_eq "v2.0.0" "$(release_next_tag v1.99.7 minor)" \
        "second major carry"
)

test_patch_and_feature_reset_behavior() (
    set -euo pipefail
    assert_eq "v1.99.5" "$(release_next_tag v1.99.4 patch)" \
        "patch bump preserves major and minor"
    assert_eq "v0.5.0" "$(release_next_tag v0.4.7 minor)" \
        "feature bump resets patch"
)

test_conventional_commit_classification() (
    set -euo pipefail
    assert_eq "feat" "$(release_commit_type_for_subject 'feat: add a feature')" \
        "plain feature"
    assert_eq "feat" "$(release_commit_type_for_subject 'feat(core): add a feature')" \
        "scoped feature"
    assert_eq "feat" "$(release_commit_type_for_subject 'feat!: break compatibility')" \
        "breaking feature"
    assert_eq "minor" "$(release_bump_kind_for_subject 'feat(core)!: add a feature')" \
        "scoped breaking feature bump"
    assert_eq "patch" "$(release_bump_kind_for_subject 'BREAKING CHANGE: break compatibility')" \
        "breaking footer does not force a major bump"
    assert_eq "patch" "$(release_bump_kind_for_subject 'fix: correct a bug')" \
        "fix bump"
    assert_eq "patch" "$(release_bump_kind_for_subject 'docs: update the README')" \
        "docs bump"
    assert_eq "patch" "$(release_bump_kind_for_subject 'plain commit subject')" \
        "non-conventional bump"
)

test_invalid_tags_and_bump_kinds_fail() (
    set -euo pipefail
    local status=0

    release_next_tag "not-a-tag" patch >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    status=0
    release_next_tag v0.1 patch >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    status=0
    release_next_tag v0.100.0 patch >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    status=0
    release_next_tag v0.1.0 bogus >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_release_docs_consistency_and_stale_detection() (
    set -euo pipefail
    local repo status=0
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"

    (cd "${repo}" && release_verify_docs)
    printf '%s\n' \
        "The current blessed release is \`v0.1.1\`." \
        '' \
        'cargo install --git https://github.com/shukebeta/baton --tag v0.1.1 --locked' \
        >"${repo}/README.md"
    (cd "${repo}" && release_verify_docs) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
)

test_existing_v0_1_0_head_is_not_retagged() (
    set -euo pipefail
    local repo before_head after_head before_manifest after_manifest tag_count actual
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"

    before_head="$(git -C "${repo}" rev-parse HEAD)"
    before_manifest="$(<"${repo}/Cargo.toml")"
    actual="$(cd "${repo}" && release_create_tag)"
    after_head="$(git -C "${repo}" rev-parse HEAD)"
    after_manifest="$(<"${repo}/Cargo.toml")"
    tag_count="$(git -C "${repo}" tag --list 'v*' | wc -l | tr -d ' ')"

    assert_eq "v0.1.0" "${actual}" "existing release tag"
    assert_eq "${before_head}" "${after_head}" "no release commit on tagged head"
    assert_eq "${before_manifest}" "${after_manifest}" "manifest unchanged on tagged head"
    assert_eq "1" "${tag_count}" "no duplicate release tag"
)

test_unreachable_higher_tag_is_ignored() (
    set -euo pipefail
    local repo release_branch latest_tag tag version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"
    release_branch="$(git -C "${repo}" branch --show-current)"

    git -C "${repo}" checkout -q -b unrelated-release-tag
    printf 'unrelated release\n' >"${repo}/unrelated.txt"
    git -C "${repo}" add unrelated.txt
    git -C "${repo}" commit -q -m "chore: unrelated release tag"
    git -C "${repo}" tag v9.99.0
    git -C "${repo}" checkout -q "${release_branch}"

    latest_tag="$(cd "${repo}" && release_latest_tag)"
    assert_eq "v0.1.0" "${latest_tag}" \
        "latest release ignores unrelated branch tags"

    printf 'feature\n' >"${repo}/feature.txt"
    git -C "${repo}" add feature.txt
    git -C "${repo}" commit -q -m "feat: add release behavior"

    tag="$(cd "${repo}" && release_create_tag)"
    version="${tag#v}"
    assert_eq "v0.2.0" "${tag}" "feature release uses reachable baseline"
    assert_eq "${version}" "$(cd "${repo}" && release_manifest_version)" \
        "manifest matches reachable release tag"
    assert_eq "${version}" "$(cd "${repo}" && release_lockfile_version)" \
        "lockfile matches reachable release tag"
    assert_eq "$(git -C "${repo}" rev-parse HEAD)" \
        "$(git -C "${repo}" rev-parse "${tag}^{commit}")" \
        "release tag points at manifest update"
)

test_release_updates_manifest_lock_and_matching_tag() (
    set -euo pipefail
    local repo baseline_head tag tag_head version manifest_version lock_version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"
    baseline_head="$(git -C "${repo}" rev-parse HEAD)"
    printf 'feature\n' >"${repo}/feature.txt"
    git -C "${repo}" add feature.txt
    git -C "${repo}" commit -q -m "feat: add release behavior"

    tag="$(cd "${repo}" && release_create_tag)"
    version="${tag#v}"
    manifest_version="$(cd "${repo}" && release_manifest_version)"
    lock_version="$(cd "${repo}" && release_lockfile_version)"
    tag_head="$(git -C "${repo}" rev-parse "${tag}^{commit}")"

    assert_eq "v0.2.0" "${tag}" "feature release tag"
    assert_eq "0.2.0" "${version}" "tag version"
    assert_eq "${version}" "${manifest_version}" "manifest matches tag"
    assert_eq "${version}" "${lock_version}" "lockfile matches tag"
    assert_eq "$(git -C "${repo}" rev-parse HEAD)" "${tag_head}" \
        "tag points at manifest update"
    assert_eq "${baseline_head}" "$(git -C "${repo}" rev-parse v0.1.0^{commit})" \
        "historical baseline tag is unchanged"
    git -C "${repo}" show "${tag}:Cargo.toml" | grep -Fx 'version = "0.2.0"' >/dev/null
    git -C "${repo}" show "${tag}:Cargo.lock" | grep -Fx 'version = "0.2.0"' >/dev/null
    git -C "${repo}" show "${tag}:README.md" | grep -Fx "The current blessed release is \`v0.2.0\`." >/dev/null
    git -C "${repo}" show "${tag}:README.md" | grep -Fx 'cargo install --git https://github.com/shukebeta/baton --tag v0.2.0 --locked' >/dev/null
)

test_patch_release_updates_manifest_lock_and_matching_tag() (
    set -euo pipefail
    local repo tag version
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"
    printf 'documentation\n' >"${repo}/docs.txt"
    git -C "${repo}" add docs.txt
    git -C "${repo}" commit -q -m "docs: describe releases"

    tag="$(cd "${repo}" && release_create_tag)"
    version="${tag#v}"

    assert_eq "v0.1.1" "${tag}" "patch release tag"
    assert_eq "${version}" "$(cd "${repo}" && release_manifest_version)" \
        "patch manifest matches tag"
    assert_eq "${version}" "$(cd "${repo}" && release_lockfile_version)" \
        "patch lockfile matches tag"
)

# Leave v0.1.1 on a side branch and two commits since v0.1.0 on the original one.
make_orphan_tag_fixture() {
    local repo="${1}" release_branch

    make_fixture "${repo}"
    release_branch="$(git -C "${repo}" branch --show-current)"
    git -C "${repo}" checkout -q -b rejected-release
    git -C "${repo}" commit -q --allow-empty -m "fix: rejected release"
    git -C "${repo}" tag v0.1.1
    git -C "${repo}" checkout -q "${release_branch}"
    git -C "${repo}" commit -q --allow-empty -m "feat: first change since the release"
    git -C "${repo}" commit -q --allow-empty -m "fix: second change since the release"
}

test_orphan_next_tag_is_skipped() (
    set -euo pipefail
    local repo orphan_before tag
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_orphan_tag_fixture "${repo}"
    orphan_before="$(git -C "${repo}" rev-parse v0.1.1)"

    tag="$(cd "${repo}" && release_create_tag 2>"${repo}/stderr.log")"

    assert_eq "v0.1.2" "${tag}" "next free patch tag, alone on stdout"
    grep -qF "'v0.1.1'" "${repo}/stderr.log" || \
        fail "stderr must name the skipped tag: $(<"${repo}/stderr.log")"
    assert_eq "0.1.2" "$(cd "${repo}" && release_manifest_version)" \
        "manifest matches the tag after a skip"
    assert_eq "0.1.2" "$(cd "${repo}" && release_lockfile_version)" \
        "lockfile matches the tag after a skip"
    (cd "${repo}" && release_verify_docs)
    assert_eq "$(git -C "${repo}" rev-parse HEAD)" \
        "$(git -C "${repo}" rev-parse "v0.1.2^{commit}")" \
        "new tag points at the release commit"
    assert_eq "${orphan_before}" "$(git -C "${repo}" rev-parse v0.1.1)" \
        "skipped tag is not moved"
)

test_release_after_skipped_tag_covers_every_commit() (
    set -euo pipefail
    local repo tag expected notes changelog
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_orphan_tag_fixture "${repo}"
    # Two dates, so the changelog renders the new release as its own group.
    tag="$(
        cd "${repo}"
        export GIT_COMMITTER_DATE="2026-01-01T12:00:00+0000"
        release_create_tag 2>/dev/null
    )"
    expected="- feat: first change since the release
- fix: second change since the release"

    notes="$(cd "${repo}" && release_generate_release_notes "${tag}")"
    assert_eq "${expected}" "$(printf '%s\n' "${notes}" | grep '^- ')" \
        "release notes cover every commit since the last tag in history"

    changelog="$(cd "${repo}" && release_generate_changelog -)"
    assert_eq "${expected}" \
        "$(printf '%s\n' "${changelog}" | sed -n "/^## ${tag} /,/^## v0.1.0 /p" | grep '^- ')" \
        "changelog covers every commit since the last tag in history"
)

# Run the workflow's own push command against a remote whose main moved after
# the release checkout.
test_rejected_release_push_leaves_no_tag() (
    set -euo pipefail
    local root push_command tag_expression tag remote_main status=0
    root="$(mktemp -d)"
    trap 'rm -rf "${root}"' EXIT

    # Windows checkouts may use CRLF, which neither the command nor the
    # version-file parsers accept.
    push_command="$(tr -d '\r' <"${ROOT}/.github/workflows/release.yml" | \
        sed -n 's/^ *run: \(git push .*\)$/\1/p')"
    assert_eq "1" "$(printf '%s\n' "${push_command}" | grep -c '^git push ')" \
        "exactly one git push in release.yml"

    mkdir "${root}/seed"
    make_fixture "${root}/seed"
    git -C "${root}/seed" branch -M main
    git clone -q --bare "${root}/seed" "${root}/remote.git"
    git clone -q -c core.autocrlf=false "${root}/remote.git" "${root}/checkout"
    git -C "${root}/checkout" config user.email "release-test@baton.local"
    git -C "${root}/checkout" config user.name "baton release test"
    git -C "${root}/checkout" commit -q --allow-empty -m "fix: release me"
    tag="$(cd "${root}/checkout" && release_create_tag)"

    git -C "${root}/seed" commit -q --allow-empty -m "fix: main moved"
    git -C "${root}/seed" push -q "${root}/remote.git" main
    remote_main="$(git -C "${root}/remote.git" rev-parse main)"

    tag_expression='${{ steps.release.outputs.tag }}'
    push_command="${push_command//"${tag_expression}"/${tag}}"
    (cd "${root}/checkout" && GITHUB_REF_NAME=main bash -c "${push_command}") \
        >"${root}/push.log" 2>&1 || status="$?"

    assert_rc_nonzero "${status}"
    grep -qF '[rejected]' "${root}/push.log" || \
        fail "the push must fail because main moved: $(<"${root}/push.log")"
    assert_eq "${remote_main}" "$(git -C "${root}/remote.git" rev-parse main)" \
        "remote main is unchanged"
    assert_eq "v0.1.0" "$(git -C "${root}/remote.git" tag --list)" \
        "remote has no new tag"
)

# Commit and tag with pinned dates so the changelog's date grouping is
# deterministic regardless of when or where the suite runs.
changelog_commit() {
    local repo="${1}" date="${2}" subject="${3}"

    printf '%s\n' "${subject}" >>"${repo}/log.txt"
    git -C "${repo}" add log.txt
    GIT_AUTHOR_DATE="${date}T12:00:00+0000" GIT_COMMITTER_DATE="${date}T12:00:00+0000" \
        git -C "${repo}" commit -q -m "${subject}"
}

changelog_tag() {
    local repo="${1}" date="${2}" tag="${3}"

    GIT_COMMITTER_DATE="${date}T12:00:00+0000" git -C "${repo}" tag -f "${tag}" >/dev/null
}

# Baseline v0.1.0, then a 2026-02-01 day carrying v0.2.0 and v0.2.1 with one
# commit per bucket (committed out of bucket order on purpose), then a lone
# v0.2.2 on 2026-03-05.
make_changelog_fixture() {
    local repo="${1}"

    make_fixture "${repo}"
    # make_fixture commits at wall-clock time; re-stamp the baseline so no group
    # date in this fixture depends on the current date.
    GIT_AUTHOR_DATE="2026-01-01T12:00:00+0000" GIT_COMMITTER_DATE="2026-01-01T12:00:00+0000" \
        git -C "${repo}" commit -q --amend --no-edit --date="2026-01-01T12:00:00+0000"
    changelog_tag "${repo}" 2026-01-01 v0.1.0

    changelog_commit "${repo}" 2026-02-01 "docs: describe the first feature"
    changelog_commit "${repo}" 2026-02-01 "feat: add the first feature"
    changelog_commit "${repo}" 2026-02-01 "feat: add the second feature"
    changelog_commit "${repo}" 2026-02-01 "chore(release): v0.2.0 [skip ci]"
    changelog_tag "${repo}" 2026-02-01 v0.2.0
    changelog_commit "${repo}" 2026-02-01 "unconventional subject line"
    changelog_commit "${repo}" 2026-02-01 "perf: speed up the first feature"
    changelog_commit "${repo}" 2026-02-01 "fix: correct the first feature"
    changelog_commit "${repo}" 2026-02-01 "refactor: tidy the first feature"
    changelog_commit "${repo}" 2026-02-01 "docs: regenerate changelog [skip ci]"
    changelog_tag "${repo}" 2026-02-01 v0.2.1

    changelog_commit "${repo}" 2026-03-05 "fix: adjust after the release"
    changelog_tag "${repo}" 2026-03-05 v0.2.2
}

test_generate_changelog_headings_and_tag_grouping() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_changelog -)"

    assert_eq "_Generated from release tags with \`bash scripts/release.sh generate-changelog\`._" \
        "$(printf '%s\n' "${generated}" | grep -F 'Generated from release tags')" \
        "generated-from-tags header"

    # Newest-first; same-day tags collapse into one newest-to-oldest heading,
    # and the oldest tag stands alone even though it is a root commit.
    assert_eq "## v0.2.2 (2026-03-05)
## v0.2.1 … v0.2.0 (2026-02-01)
## v0.1.0 (2026-01-01)" \
        "$(printf '%s\n' "${generated}" | grep '^## ')" \
        "tag group headings"
)

test_generate_changelog_bucket_order_and_skip_ci_filtering() (
    set -euo pipefail
    local repo generated group
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_changelog -)"
    group="$(printf '%s\n' "${generated}" | sed -n '/^## v0.2.1 /,/^## v0.1.0 /p')"

    # Rendered in the fixed order, not the order the commits landed in.
    assert_eq "### Features
### Fixes
### Refactors
### Performance
### Docs
### Other Changes" \
        "$(printf '%s\n' "${group}" | grep '^### ')" \
        "fixed section order within a group"

    assert_eq "- feat: add the first feature
- feat: add the second feature" \
        "$(printf '%s\n' "${group}" | sed -n '/^### Features$/,/^$/p' | grep '^- ')" \
        "feature entries in commit order"
    assert_eq "- unconventional subject line" \
        "$(printf '%s\n' "${group}" | sed -n '/^### Other Changes$/,/^$/p' | grep '^- ')" \
        "non-conventional subject falls into Other Changes"

    assert_eq "" "$(printf '%s\n' "${generated}" | grep -F '[skip ci]' || true)" \
        "release and changelog commits never appear as entries"

    # The lone-tag group has only the one bucket its single commit belongs to.
    assert_eq "### Fixes" \
        "$(printf '%s\n' "${generated}" | sed -n '/^## v0.2.2 /,/^## v0.2.1 /p' | grep '^### ')" \
        "empty sections are omitted"
)

test_generate_changelog_writes_file_idempotently() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    generated="$(cd "${repo}" && release_generate_changelog -)"
    ( cd "${repo}" && release_generate_changelog CHANGELOG.md )
    assert_eq "${generated}" "$(cat "${repo}/CHANGELOG.md")" \
        "file output matches stdout output"

    ( cd "${repo}" && release_generate_changelog CHANGELOG.md )
    assert_eq "${generated}" "$(cat "${repo}/CHANGELOG.md")" \
        "a second run leaves the file unchanged"

    # A failed generation must not truncate the existing file.
    printf 'sentinel\n' >"${repo}/CHANGELOG.md"
    status=0
    (
        cd "${repo}"
        # shellcheck disable=SC2329  # invoked indirectly by the helper below
        release_changelog_document() { return 1; }
        release_generate_changelog CHANGELOG.md
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "sentinel" "$(cat "${repo}/CHANGELOG.md")" \
        "a failed run leaves the existing changelog intact"
    assert_eq "" "$(cd "${repo}" && find . -maxdepth 1 -name 'CHANGELOG.md.*' -print)" \
        "a failed run leaves no staging file behind"
)

# Make `git tag` fail while every other git subcommand keeps working, so a
# caller can distinguish an unreadable tag list from a tag-less repository.
# Defining it as a shell function shadows the real binary for release.sh, which
# keeps this portable to the Windows leg of the matrix.
fail_git_tag() {
    # shellcheck disable=SC2329  # invoked indirectly, through release.sh
    git() {
        case "${1:-}" in
            tag)
                return 1
                ;;
        esac
        command git "$@"
    }
}

# The final replacement is the only step that can touch the target, so each way
# it can fail must leave the previous changelog readable and unchanged.
test_generate_changelog_failures_preserve_the_existing_file() (
    set -euo pipefail
    local repo status
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"
    printf 'sentinel\n' >"${repo}/CHANGELOG.md"

    # Failure of the rename itself, i.e. after the content is fully generated.
    status=0
    (
        cd "${repo}"
        # shellcheck disable=SC2329  # shadows the external mv for release.sh
        mv() { return 1; }
        release_generate_changelog CHANGELOG.md
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "sentinel" "$(cat "${repo}/CHANGELOG.md")" \
        "a failed replacement leaves the existing changelog intact"
    assert_eq "" "$(cd "${repo}" && find . -maxdepth 1 -name 'CHANGELOG.md.*' -print)" \
        "a failed replacement leaves no staging file behind"

    # A broken tag lookup must not render an empty changelog over a valid one.
    status=0
    (
        cd "${repo}"
        # shellcheck disable=SC2329  # invoked indirectly by the helper below
        release_tags_desc() { return 1; }
        release_generate_changelog CHANGELOG.md
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "sentinel" "$(cat "${repo}/CHANGELOG.md")" \
        "a failed tag lookup leaves the existing changelog intact"

    # The same must hold when `git tag` itself is what fails, rather than the
    # enumeration helper: an unreadable tag list is not a tag-less repository.
    status=0
    (
        cd "${repo}"
        fail_git_tag
        release_tags_desc
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    status=0
    (
        cd "${repo}"
        fail_git_tag
        release_generate_changelog CHANGELOG.md
    ) >/dev/null 2>&1 || status="$?"
    assert_rc_nonzero "${status}"
    assert_eq "sentinel" "$(cat "${repo}/CHANGELOG.md")" \
        "a failing git tag leaves the existing changelog intact"
    assert_eq "" "$(cd "${repo}" && find . -maxdepth 1 -name 'CHANGELOG.md.*' -print)" \
        "a failing git tag leaves no staging file behind"

    # A missing target directory is refused before anything is staged.
    status=0
    (cd "${repo}" && release_generate_changelog no/such/dir/CHANGELOG.md) >/dev/null 2>&1 \
        || status="$?"
    assert_rc_nonzero "${status}"
)

test_generate_changelog_covers_a_root_commit_in_a_multi_tag_group() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_fixture "${repo}"
    # The baseline is the root commit; putting a second tag on the same date
    # makes the oldest group span down to a commit with no parent.
    GIT_AUTHOR_DATE="2026-01-01T12:00:00+0000" GIT_COMMITTER_DATE="2026-01-01T12:00:00+0000" \
        git -C "${repo}" commit -q --amend --no-edit --date="2026-01-01T12:00:00+0000"
    changelog_tag "${repo}" 2026-01-01 v0.1.0
    changelog_commit "${repo}" 2026-01-01 "fix: repair the baseline"
    changelog_tag "${repo}" 2026-01-01 v0.1.1

    generated="$(cd "${repo}" && release_generate_changelog -)"

    assert_eq "## v0.1.1 … v0.1.0 (2026-01-01)" \
        "$(printf '%s\n' "${generated}" | grep '^## ')" \
        "root-commit group heading"
    assert_eq "- chore: release baseline" \
        "$(printf '%s\n' "${generated}" | sed -n '/^### Other Changes$/,/^$/p' | grep '^- ')" \
        "the root commit is still listed"
    assert_eq "- fix: repair the baseline" \
        "$(printf '%s\n' "${generated}" | sed -n '/^### Fixes$/,/^$/p' | grep '^- ')" \
        "the non-root commit is still listed"
)

test_generate_release_notes_for_one_tag() (
    set -euo pipefail
    local repo generated
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    make_changelog_fixture "${repo}"

    # v0.2.1 is not HEAD, proving that notes use the requested tag's reachable
    # history rather than the later changelog/tag history at HEAD.
    generated="$(cd "${repo}" && release_generate_release_notes v0.2.1)"
    assert_eq "## v0.2.1 (2026-02-01)" \
        "$(printf '%s\n' "${generated}" | grep '^## ')" \
        "single-tag release-notes heading"
    assert_eq "- fix: correct the first feature
- refactor: tidy the first feature
- perf: speed up the first feature
- unconventional subject line" \
        "$(printf '%s\n' "${generated}" | grep '^- ')" \
        "single-tag release entries"
    assert_eq "" \
        "$(printf '%s\n' "${generated}" | grep -F 'fix: adjust after the release' || true)" \
        "later tag entries stay out of release notes"
    assert_eq "" \
        "$(printf '%s\n' "${generated}" | grep -F '[skip ci]' || true)" \
        "skip-ci entries stay out of release notes"
)

test_generate_changelog_without_release_tags() (
    set -euo pipefail
    local repo
    repo="$(mktemp -d)"
    trap 'rm -rf "${repo}"' EXIT
    git -C "${repo}" init -q
    git -C "${repo}" config user.email "release-test@baton.local"
    git -C "${repo}" config user.name "baton release test"
    changelog_commit "${repo}" 2026-01-01 "feat: untagged work"

    assert_eq "No release tags yet." \
        "$(cd "${repo}" && release_generate_changelog - | grep -F 'No release tags')" \
        "untagged repository renders the empty-changelog notice"
)

tests=(
    test_next_version_baseline_and_empty_repo
    test_next_version_mid_range_and_boundaries
    test_patch_and_feature_reset_behavior
    test_conventional_commit_classification
    test_invalid_tags_and_bump_kinds_fail
    test_npm_zip_extraction_falls_back_to_powershell
    test_npm_platform_matrix_and_staging
    test_npm_pack_checksums
    test_npm_publish_path_is_unambiguous
    test_npm_publish_root_waits_for_every_platform
    test_npm_publish_stops_at_the_limit
    test_npm_publish_rerun_finishes_a_partial_publish
    test_npm_publish_rerun_accepts_a_root_published_earlier
    test_npm_publish_failures_are_not_success
    test_npm_publish_dist_tag
    test_promote_selects_the_version
    test_promote_failures_change_nothing
    test_release_workflow_channels
    test_release_workflow_promotion_never_builds
    test_npm_install_verb
    test_npm_install_over_running_binary
    test_npm_install_hint
    test_release_docs_consistency_and_stale_detection
    test_existing_v0_1_0_head_is_not_retagged
    test_unreachable_higher_tag_is_ignored
    test_release_updates_manifest_lock_and_matching_tag
    test_patch_release_updates_manifest_lock_and_matching_tag
    test_orphan_next_tag_is_skipped
    test_release_after_skipped_tag_covers_every_commit
    test_rejected_release_push_leaves_no_tag
    test_generate_changelog_headings_and_tag_grouping
    test_generate_changelog_bucket_order_and_skip_ci_filtering
    test_generate_changelog_writes_file_idempotently
    test_generate_changelog_covers_a_root_commit_in_a_multi_tag_group
    test_generate_release_notes_for_one_tag
    test_generate_changelog_failures_preserve_the_existing_file
    test_generate_changelog_without_release_tags
)

for test_name in "${tests[@]}"; do
    "${test_name}"
    printf 'ok - %s\n' "${test_name}"
done
printf 'release tests: %s passed\n' "${#tests[@]}"
