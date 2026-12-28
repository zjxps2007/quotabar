#!/usr/bin/env python3
"""Prepare an isolated legacy test suite with this checkout's Rust application."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile


ROOT = Path(__file__).resolve().parents[1]
DIRECTORIES = ("native/", "vendor/", "shared/", "windows/assets/", "windows/installer/", "macos/assets/")
FILES = {
    "Cargo.toml", "Cargo.lock", ".cargo/config.toml", "build.rs", "LICENSE", "NOTICE",
    "macos/scripts/build.sh", "macos/scripts/build-native.sh", "macos/scripts/package.sh",
    "windows/scripts/build-native.ps1", "windows/scripts/package.ps1",
    "windows/scripts/package-installer.ps1", "windows/scripts/write-update-version.ps1",
    "windows/scripts/ComponentVersion.csproj", "windows/scripts/get-inno.ps1",
    "windows/scripts/common.ps1", "windows/global.json",
    "windows/tests/resident_contract.rs", "windows/tests/capture-window.rs",
    "scripts/prepare_legacy_validation.py",
}


def git(*args, cwd=ROOT):
    return subprocess.check_output(["git", *args], cwd=cwd)


def production_files():
    names = git("ls-files", "--cached", "--others", "--exclude-standard", "-z").decode().split("\0")
    return sorted({name for name in names if name and
                   (name in FILES or name.startswith(DIRECTORIES)) and (ROOT / name).is_file()})


def inside(root, path):
    path = path.resolve()
    if not path.is_relative_to(root.resolve()):
        raise ValueError(f"Validation path escaped its workspace: {path}")
    return path


def extract_snapshot(data, destination):
    # Git archives contain only regular files, directories and repository symlinks.
    # Materialize the resource symlink on Windows, where symlink creation may be disabled.
    links = []
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        for member in archive:
            path = inside(destination, destination / member.name)
            if member.isdir():
                path.mkdir(parents=True, exist_ok=True)
            elif member.issym():
                links.append((destination / member.name, member.linkname))
            elif member.isfile():
                path.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as source:
                    path.write_bytes(source.read())
                path.chmod(member.mode)
            else:
                raise ValueError(f"Unexpected legacy archive entry: {member.name}")
    for path, name in links:
        target = inside(destination, path.parent / name)
        inside(destination, path.parent)
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.is_symlink() or path.is_file():
            path.unlink()
        if path.exists():
            raise ValueError(f"Unexpected resource directory: {path}")
        if os.name == "nt":
            shutil.copytree(target, path) if target.is_dir() else shutil.copy2(target, path)
        else:
            path.symlink_to(name, target_is_directory=target.is_dir())


def replace_exact(root, name, *changes):
    path = inside(root, root / name)
    text = path.read_text(encoding="utf-8")
    for original, replacement in changes:
        if text.count(original) != 1:
            raise ValueError(f"Unexpected archived fixture in {name}: {original!r}")
        text = text.replace(original, replacement, 1)
    path.write_text(text, encoding="utf-8")


def activity_weeks():
    source = (ROOT / "native/usage.rs").read_text(encoding="utf-8")
    match = re.search(r"^pub const ACTIVITY_WEEKS: u64 = ([1-9][0-9]*);$", source, re.M)
    if match is None:
        raise ValueError("Cannot find the Dashboard activity period")
    return int(match[1])


def adapt_reference_activity(root, platform):
    # Compare the same time range in the archived UI and the current Dashboard.
    weeks = activity_weeks()
    if platform == "macos":
        replace_exact(root, "macos/Sources/UsageCore/UsageActivity.swift",
                      ("public static let weeks = 26", f"public static let weeks = {weeks}"))
        replace_exact(root, "macos/Sources/QuotaBar/MonitorStore.swift",
                      ("        let points = (0..<UsageActivity.historyDays).flatMap",
                       "        let fromMonday = (Calendar.current.component(.weekday, from: now) + 5) % 7\n"
                       "        let previewDays = (UsageActivity.weeks - 1) * 7 + fromMonday + 1\n"
                       "        let points = (0..<previewDays).flatMap"))
        for name in ("ActivityView.swift", "Views.swift"):
            replace_exact(root, f"macos/Sources/QuotaBar/{name}", ("최근 26주", f"최근 {weeks}주"))
    else:
        replace_exact(root, "windows/src/QuotaBar.Dashboard/DashboardPage.cs",
                      ("최근 26주", f"최근 {weeks}주"), ("26-week window", f"{weeks}-week window"),
                      ("- 25 * 7", f"- {weeks - 1} * 7"), ("i < 26; i++", f"i < {weeks}; i++"),
                      ("/ 26 - 3", f"/ {weeks} - 3"), ("column < 26; column++", f"column < {weeks}; column++"),
                      ("Math.Min(3, 26 - column)", f"Math.Min(3, {weeks} - column)"))


def adapt_provider_comparisons(root):
    # The archived apps still offer Gemini. Exercise shared connection flows on
    # both apps and check each app's actual provider list and keyboard selection.
    def update(name, *changes):
        replace_exact(root, name, *changes)

    weeks = activity_weeks()
    update("macos/scripts/compare_monitor.py",
           ('("codex", "gemini")[index % 2]', '"codex"'),
           ('    assert len(rows) == len(snapshots) == 4 and len(report["days"]) == 364',
            '    assert len(rows) == len(snapshots) == 4'),
           ('    today = date.fromisoformat(report["days"][0]["day"])',
            '    today = date.fromisoformat(report["days"][0]["day"])\n'
            f'    history_days = ({weeks} - 1) * 7 + today.weekday() + 1\n'
            '    assert len(report["days"]) == history_days * 2'))
    update("macos/scripts/monitor_providers.py",
           ('        ("gemini", gemini, GEMINI, [40, 90, 100], UNSUPPORTED),\n', ''),
           ('                        "assist 200", "gemini 200", "assist 200", "gemini 403", "assist 200", "gemini 200",\n', ''))
    update("macos/scripts/dashboard-ui-driver.m",
           ('@[@"전체 Provider", @"Gemini"]', '@[@"전체 Provider", @"Codex", @"Claude"]'),
           ('        return visibleText([dir URLByAppendingPathComponent:@"frame.png"], op);',
            '        NSURL *frame = [dir URLByAppendingPathComponent:@"frame.png"];\n'
            '        if ([op isEqual:@"activityTotals"]) {\n'
            '            // Read exact static text where the AppKit accessibility tree exposes it.\n'
            '            BOOL claude = control(window, @"총 560 tokens", nil, YES) != nil;\n'
            '            BOOL codex = control(window, @"총 810 tokens", nil, YES) != nil;\n'
            '            if (claude && codex) return @{@"claude": @YES, @"codex": @YES};\n'
            '            NSDictionary *visible = visibleText(frame, op);\n'
            '            if ((claude || [visible[@"claude"] boolValue]) &&\n'
            '                (codex || [visible[@"codex"] boolValue])) return @{@"claude": @YES, @"codex": @YES};\n'
            '            return visible;\n'
            '        }\n'
            '        return visibleText(frame, op);'))
    update("macos/scripts/dashboard_actions.py",
           ('class Controls:\n    def __init__(self, folder, child):',
            'class Controls:\n'
            '    def copy_text(self, label, after_selection=None):\n'
            '        expected = {"text": label}\n'
            '        # Retry the drag when the field editor misses tracking on a CI runner.\n'
            '        for attempt in range(5):\n'
            '            try:\n'
            '                self.request("selectText", label)\n'
            '                self.request("selectedText", expected=expected, timeout=2)\n'
            '                if after_selection is not None:\n'
            '                    after_selection()\n'
            '                    self.request("selectedText", expected=expected, timeout=2)\n'
            '                self.request("copySelection")\n'
            '                return self.request("selectionClipboard", expected=expected, timeout=2)\n'
            '            except TimeoutError:\n'
            '                if attempt == 4:\n'
            '                    raise\n\n'
            '    def __init__(self, folder, child):'),
           ('                controls.request("selectText", FILE_ERROR_TEXT)\n'
            '                controls.request("selectedText", expected={"text": FILE_ERROR_TEXT})\n'
            '                controls.request("copySelection")\n'
            '                help_text["connectionErrorClipboard"] = controls.request("selectionClipboard")',
            '                help_text["connectionErrorClipboard"] = controls.copy_text(FILE_ERROR_TEXT)'),
           ('            for previous, provider in (("전체 Provider", "Gemini"), ("Gemini", "전체 Provider")):',
            '            third_provider = "Antigravity" if executable == dashboard.APP else "Gemini"\n'
            '            for previous, provider in (("전체 Provider", "Claude"), ("Claude", "전체 Provider")):'),
           ('selection["choices"] != ["전체 Provider", "Codex", "Claude", "Gemini"]',
            'selection["choices"] != ["전체 Provider", "Codex", "Claude", third_provider]'),
           ('                observed.append({"providerFilter": selection})',
            '                observed.append({"providerFilter": {**selection, "choices": selection["choices"][:-1]}})'),
           ('                ("Gemini", "gemini", Path.home() / ".gemini" / "oauth_creds.json"),\n', ''),
           ('                if provider == "gemini":\n                    help_text["connectionFields"] = controls.request("editableFields")',
            '                help_text["connectionFields"] = controls.request("editableFields")'),
           ('            controls.request("press", "Gemini")\n            alias_hint',
            '            controls.request("press", "파일 가져오기")\n            alias_hint'),
           ('edited != {"provider": "gemini",', 'edited != {"provider": "codex",'),
           ('            for name in ("Claude", "Gemini"):', '            for name in ("Claude",):'),
           ('        def copy_selection(key, label, scene):\n'
            '            try:\n'
            '                controls.request("selectText", label)\n'
            '                capture(scene)\n'
            '                observed[key + "SelectionStyle"] = controls.request("selectionStyle")\n'
            '                controls.request("selectedText", expected={"text": label})\n'
            '                controls.request("copySelection")\n'
            '                observed[key + "Clipboard"] = controls.request("selectionClipboard")',
            '        def copy_selection(key, label, scene):\n'
            '            def capture_selection():\n'
            '                capture(scene)\n'
            '                observed[key + "SelectionStyle"] = controls.request("selectionStyle")\n'
            '\n'
            '            try:\n'
            '                observed[key + "Clipboard"] = controls.copy_text(label, capture_selection)'),
           ('        for route in (*dashboard.ROUTES, "remove", "message",',
            '        common_routes = tuple(route for route in dashboard.ROUTES if route != "connect-gemini")\n'
            '        for route in (*common_routes, "remove", "message",'),
           ('comparison_errors(results["comparisons"], 70,', 'comparison_errors(results["comparisons"], 68,'))

    actions = root / "windows/tests/QuotaBar.Tests/DashboardActions.cs"
    if actions.is_file():
        update("windows/tests/QuotaBar.Tests/DashboardActions.cs",
               ('                TypeKey(provider, "g"); // Typing G selects Gemini.\n'
                '                ExpectProviderControl("Gemini Code Assist의 현재 지원 대상 조직 계정만 연결할 수 있습니다. 개인용 종료 및 서버 정책에 따라 조회가 거절될 수 있습니다.", "Gemini after typing G");',
                '                TypeKey(provider, side == "candidate" ? "a" : "g");\n'
                '                if (side == "candidate")\n'
                '                    ExpectProviderControl("CLI 1.5.22 이상이 필요합니다. 현재 CLI 세션의 모델별 잔여 한도와 초기화 시각을 읽습니다.", "Antigravity after typing A");\n'
                '                else\n'
                '                    ExpectProviderControl("Gemini Code Assist의 현재 지원 대상 조직 계정만 연결할 수 있습니다. 개인용 종료 및 서버 정책에 따라 조회가 거절될 수 있습니다.", "Gemini after typing G");'))
        update("windows/tests/QuotaBar.Tests/DashboardVisible.cs",
               ('                        provider.SetFocus();\n'
                '                        TypeKey(provider, "{DOWN}");\n'
                '                        Wait(() => dialog.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.NameProperty,\n'
                '                            "Gemini Code Assist의 현재 지원 대상 조직 계정만 연결할 수 있습니다. 개인용 종료 및 서버 정책에 따라 조회가 거절될 수 있습니다.")), "Gemini 설명");\n'
                '                        Save(owned, "connect-gemini");\n', ''),
               ('            const int expectedPairs = 28;', '            const int expectedPairs = 26;'))
        update("windows/tests/QuotaBar.Tests/DashboardLifecycle.cs",
               ("Each seeded 26-week calendar", f"Each seeded {weeks}-week calendar"),
               ("capturesValid &= cells >= 13;", f"capturesValid &= cells >= {(weeks + 1) // 2};"))


def prepare(destination=None):
    metadata = json.loads((ROOT / "shared/legacy-validation.json").read_bytes())
    revision = git("rev-parse", "HEAD").decode().strip()
    files = production_files()
    digest = hashlib.sha256()
    digest.update(Path(__file__).read_bytes())
    hashes = {}
    for name in files:
        value = hashlib.sha256((ROOT / name).read_bytes()).hexdigest()
        hashes[name] = value
        digest.update((name + "\0" + value + "\n").encode())
    fingerprint = digest.hexdigest()
    marker = {"sourceRepository": str(ROOT), "sourceCommit": revision,
              "sourceFingerprint": fingerprint, "legacyCommit": metadata["legacyCommit"]}
    if destination is None:
        destination = ROOT / ".tools/legacy-validation" / (revision[:7] + "-" + fingerprint[:12])
    destination = destination.resolve()
    if destination == ROOT or ROOT.is_relative_to(destination):
        raise ValueError("The validation workspace must not contain the source checkout")
    receipt = destination / ".quotabar-legacy-validation.json"
    if destination.exists():
        if not receipt.is_file() or json.loads(receipt.read_bytes()) != marker:
            raise ValueError(f"Destination is not this source's prepared workspace: {destination}")
        if any(not (destination / name).is_file() or
               hashlib.sha256((destination / name).read_bytes()).hexdigest() != value
               for name, value in hashes.items()):
            raise ValueError("Production files in the validation workspace were modified")
        return destination
    archive = metadata["legacyCommit"] + ":" + metadata["archiveDirectory"]
    if subprocess.run(["git", "cat-file", "-e", archive], cwd=ROOT,
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
        subprocess.run(["git", "fetch", "--no-tags", "origin", "legacy"], cwd=ROOT, check=True)
    if git("rev-parse", archive).decode().strip() != metadata["archiveTree"]:
        raise ValueError("Legacy validation tree does not match its pinned revision")
    destination.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "-c", "core.longpaths=true", "clone", "--shared", "--no-checkout",
                    "--quiet", str(ROOT), str(destination)], check=True)
    subprocess.run(["git", "config", "core.longpaths", "true"], cwd=destination, check=True)
    subprocess.run(["git", "checkout", "--quiet", "--detach", revision], cwd=destination, check=True)
    extract_snapshot(git("archive", archive), destination)
    # Share the compiler cache with the clean source checkout. Product packaging
    # runs there; only the compatibility suite runs in this reconstructed clone.
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    link = destination / "target"
    if link.exists() or link.is_symlink():
        raise ValueError("Unexpected target directory in the archived source")
    if os.name == "nt":
        environment = {**os.environ, "QUOTABAR_CACHE_LINK": str(link),
                       "QUOTABAR_CACHE_TARGET": str(target)}
        subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command",
                        "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:QUOTABAR_CACHE_LINK -Target $env:QUOTABAR_CACHE_TARGET | Out-Null"],
                       env=environment, check=True)
    else:
        link.symlink_to(target, target_is_directory=True)
    if not link.samefile(target):
        raise ValueError("Compiler cache link does not point to the source checkout")
    # Replace production directories completely, preserving the archived test code.
    for name in DIRECTORIES:
        path = inside(destination, destination / name)
        if path.exists():
            if path.is_symlink():
                raise ValueError(f"Production directory must not be a symlink: {path}")
            shutil.rmtree(path)
    for name in files:
        target = inside(destination, destination / name)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / name, target)
    # NOTICE changes when implementation paths and shipped dependencies change.
    # Give both renderers the current document, keeping all UI assertions intact.
    comparison = destination / "macos/scripts/compare-dashboard.py"
    text = comparison.read_text(encoding="utf-8")
    anchor = '    src = work / "macos/Sources/QuotaBar"'
    if text.count(anchor) != 1:
        raise ValueError("Unexpected archived reference builder")
    text = text.replace(anchor, '    (work / "NOTICE").write_bytes((dashboard.ROOT / "NOTICE").read_bytes())\n'
                        '    (work / "shared/version.json").write_bytes((dashboard.ROOT / "shared/version.json").read_bytes())\n'
                        '    subprocess.run(["python3", dashboard.ROOT / "scripts/prepare_legacy_validation.py",\n'
                        '                    "--reference-activity", "macos", "--destination", work], check=True)\n'
                        + anchor)
    comparison.write_text(text, encoding="utf-8")
    adapt_provider_comparisons(destination)
    # Preserve the signed helper/tamper cases. The three resident scenarios now
    # exercise actual discovery, download, restart and rollback with no .sig file.
    integration = destination / "windows/tests/QuotaBar.Tests/UpdateIntegration.cs"
    if integration.is_file():
        text = integration.read_text(encoding="utf-8")
        writes = 'PrivateFiles.Write(Path.Combine(directory, "update-manifest.json"), manifest); PrivateFiles.Write(Path.Combine(directory, "update-manifest.sig"), signature);'
        feed = '            if (resident)\n            {\n                PrivateFiles.Write(Path.Combine(directory, "feed.json")'
        if text.count(writes) != 1 or text.count(feed) != 1 or text.count('signed payload') != 1:
            raise ValueError("Unexpected archived update integration fixture")
        text = text.replace(writes, writes.replace('; PrivateFiles.Write', '; if (!resident) PrivateFiles.Write'))
        text = text.replace(feed, '            if (resident)\n            {\n                Suite.Check(!File.Exists(Path.Combine(directory, "update-manifest.sig")));\n                PrivateFiles.Write(Path.Combine(directory, "feed.json")')
        text = text.replace('signed payload', '{(resident ? "unsigned" : "signed")} payload')
        integration.write_text(text, encoding="utf-8")
    # The resource symlink above may have been materialized before replacing shared/.
    if os.name == "nt":
        resources = destination / "macos/Sources/QuotaBar/Resources"
        shutil.rmtree(inside(destination, resources))
        shutil.copytree(destination / "shared/assets", resources)
    subprocess.run(["git", "remote", "set-url", "origin",
                    git("remote", "get-url", "origin").decode().strip()], cwd=destination, check=True)
    receipt.write_text(json.dumps(marker, indent=2) + "\n", encoding="utf-8")
    if any(hashlib.sha256((destination / name).read_bytes()).hexdigest() != value
           for name, value in hashes.items()):
        raise ValueError("Production overlay verification failed")
    return destination


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--destination", type=Path)
    parser.add_argument("--reference-activity", choices=("windows", "macos"),
                        help="Match the activity period in a disposable UI reference checkout")
    parser.add_argument("--script", help="Run a script from the archived validation suite")
    parser.add_argument("args", nargs=argparse.REMAINDER)
    options = parser.parse_args()
    if options.reference_activity:
        if not options.destination or not options.destination.is_dir():
            parser.error("--reference-activity requires an existing --destination")
        adapt_reference_activity(options.destination.resolve(), options.reference_activity)
        return
    root = prepare(options.destination)
    for variable in ("GITHUB_OUTPUT", "GITHUB_ENV"):
        if os.environ.get(variable):
            key = "root" if variable == "GITHUB_OUTPUT" else "QUOTABAR_VALIDATION_ROOT"
            with open(os.environ[variable], "a", encoding="utf-8") as output:
                output.write(f"{key}={root.as_posix()}\n")
    if not options.script:
        print(root)
        return 0
    script = inside(root, root / options.script)
    if script.suffix not in (".ps1", ".sh", ".py") or not script.is_file():
        raise ValueError("Expected an archived PowerShell, Bash or Python script")
    executable = {".ps1": "pwsh", ".sh": "bash", ".py": sys.executable}[script.suffix]
    args = options.args[1:] if options.args[:1] == ["--"] else options.args
    environment = dict(os.environ)
    local_tools = [ROOT / ".tools/rust/bin", ROOT / ".tools/dotnet"]
    environment["PATH"] = os.pathsep.join(str(p) for p in local_tools if p.is_dir()) + os.pathsep + environment["PATH"]
    if (ROOT / ".tools/cargo").is_dir():
        environment["CARGO_HOME"] = str(ROOT / ".tools/cargo")
    return subprocess.call([executable, str(script), *args], cwd=root, env=environment)


if __name__ == "__main__":
    raise SystemExit(main())
