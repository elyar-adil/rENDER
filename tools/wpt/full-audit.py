#!/usr/bin/env python3
"""Account for every official WPT manifest variant, with block-local iteration.

The denominator comes exclusively from the official v9 manifest, never from
the subset a local adapter can execute. An absent or partial result is not a
pass. The offline adapters are explicitly labelled; a browser/server driver
can replace them later without changing the inventory.
"""
import argparse
import collections
from concurrent.futures import ThreadPoolExecutor, as_completed
import sys
import threading
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
import tempfile
import urllib.parse
import urllib.request

import browser_reftest
import browser_crashtest
import browser_testharness
import browser_test262

PIN = "c7fdee80f3f17b4e9813964916afdfd57ace863f"
MANIFEST_URL = "https://wpt.fyi/api/manifest?sha=" + PIN
STATUSES = {"pass", "fail", "unsupported", "skip", "infrastructure", "crash",
            "timeout", "incomplete", "not_run"}


def fetch(path):
    with urllib.request.urlopen(MANIFEST_URL, timeout=180) as response:
        if response.headers.get("X-WPT-SHA") != PIN:
            raise ValueError("WPT manifest response has a different revision")
        body = response.read()
    path.write_bytes(body)
    return hashlib.sha256(body).hexdigest()


def nodes(tree, prefix=()):
    if isinstance(tree, dict):
        for name, child in sorted(tree.items()):
            yield from nodes(child, (*prefix, name))
    elif isinstance(tree, list):
        if not prefix or not tree or not isinstance(tree[0], str):
            raise ValueError(f"malformed manifest entry {prefix}")
        yield "/".join(prefix), tree[1:]
    else:
        raise ValueError(f"unknown manifest node {prefix}")


def local_path(url):
    if not isinstance(url, str):
        return None
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme or parsed.netloc or parsed.query or parsed.fragment or "%" in parsed.path:
        return None
    if "\\" in parsed.path or "\t" in parsed.path or "\n" in parsed.path:
        return None
    p = parsed.path.lstrip("/")
    if not p or any(x in ("", ".", "..") for x in p.split("/")):
        return None
    return p


def adapter(kind, source, url, data):
    # The offline renderer does not have official host/port substitution,
    # generated global contexts, fuzzy reference comparisons or WebDriver.
    # Keep each such test in the denominator rather than silently filtering it.
    plain = local_path(url) == source
    markup = PurePosixPath(source).suffix.lower() in (".html", ".htm")
    server = any(x in source for x in (".https.", ".h2.", ".sub.", ".webtransport.", ".tentative.https."))
    if kind == "reftest" and plain and not server:
        refs, meta = data[1], data[2]
        if (len(refs) == 1 and refs[0][1] == "==" and not meta.get("fuzzy") and
                not meta.get("testdriver") and local_path(refs[0][0])):
            return "static-reftest", local_path(refs[0][0]), None
        return None, None, "multiple/mismatch/fuzzy/interactive reference requires full WPT runner"
    if kind == "testharness" and plain and markup and not server:
        return "offline-testharness", None, None
    return None, None, {
        "manual": "manual verification",
        "visual": "visual verification",
        "print-reftest": "print/pagination driver not connected",
        "wdspec": "WebDriver runner not connected",
        "aamtest": "assistive-technology driver not connected",
        "test262": "embedded WPT Test262 contexts not yet executed by WPT adapter",
        "crashtest": "crashtest navigation/finish driver not connected",
    }.get(kind, "generated, secure, server-substituted or unsupported test context")


def index(manifest, browser_profile=False, browser_harness_profile=False, browser_test262_profile=False, browser_crashtest_profile=False):
    if manifest.get("version") != 9 or not isinstance(manifest.get("items"), dict):
        raise ValueError("unexpected official WPT manifest schema")
    records = []
    for kind, tree in sorted(manifest["items"].items()):
        if kind == "support":
            continue
        for source, variants in nodes(tree):
            for i, data in enumerate(variants):
                if not isinstance(data, list) or len(data) < 2:
                    raise ValueError(f"malformed variant {source}/{i}")
                url = data[0] if data[0] is not None else source
                if not isinstance(url, str):
                    raise ValueError(f"invalid URL {source}/{i}")
                url = "/" + url.lstrip("/")
                a, ref, reason = adapter(kind, source, url, data)
                browser = None
                browser_harness = None
                embedded_test262 = None
                browser_crash = None
                if browser_profile and kind == "reftest":
                    browser, reason = browser_reftest.metadata(kind, source, url, data)
                    a, ref = ("browser-reftest" if browser else None), None
                if browser_harness_profile and kind=="testharness":
                    browser_harness, reason = browser_testharness.metadata(kind,source,url,data)
                    a, ref = ("browser-testharness" if browser_harness else None), None
                if browser_test262_profile and kind == "test262":
                    embedded_test262, reason = browser_test262.metadata(kind,source,url,data)
                    a, ref = ("browser-test262" if embedded_test262 else None), None
                if browser_crashtest_profile and kind == "crashtest":
                    browser_crash, reason = browser_crashtest.metadata(kind, source, url, data)
                    a, ref = ("browser-crashtest" if browser_crash else None), None
                block = "/".join(source.split("/")[:2])
                ident = hashlib.sha256(f"{kind}\0{source}\0{i}\0{url}".encode()).hexdigest()
                record = dict(id=ident, kind=kind, source=source, url=url,
                              block=block, adapter=a, reference=ref, reason=reason)
                if browser is not None:
                    record["browser"] = browser
                if browser_harness is not None:
                    record["browser_harness"] = browser_harness
                if embedded_test262 is not None:
                    record["browser_test262"] = embedded_test262
                if browser_crash is not None:
                    record["browser_crashtest"] = browser_crash
                records.append(record)
    if not records or len({r["id"] for r in records}) != len(records):
        raise ValueError("empty or duplicate manifest inventory")
    return records


def read_rows(path):
    with path.open() as f:
        for line in f:
            if line.strip():
                yield json.loads(line)


def write_rows(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w") as f:
        for row in rows:
            f.write(json.dumps(row, ensure_ascii=True, separators=(",", ":")) + "\n")


def run_batch(batch, engine, root, kind, timeout):
    """Consume real evidence even if a test process exits nonzero.
    Retry only unresolved members by bisecting; partial results never vanish.
    """
    with tempfile.TemporaryDirectory(prefix="render-wpt-") as tmp:
        plan = Path(tmp) / "paths.txt"
        if kind == "static-reftest":
            plan.write_text("".join(f'{r["source"]}\t{r["reference"]}\n' for r in batch))
            env = dict(os.environ, RENDER_WPT_ROOT=str(root), RENDER_WPT_MANIFEST=str(plan))
            for k in ("RENDER_WPT_TEST", "RENDER_WPT_REFERENCE", "RENDER_WPT_BASELINE", "RENDER_WPT_REQUIRE_PASS"):
                env.pop(k, None)
            command = [str(engine), "--ignored", "--exact", "official_wpt_reftests", "--nocapture"]
        else:
            plan.write_text("".join(r["source"] + "\n" for r in batch))
            env = dict(os.environ)
            command = [str(engine), str(root), str(plan)]
        timed_out = False
        try:
            proc = subprocess.run(command, env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, timeout=timeout, check=False)
            raw = proc.stdout
            rc = proc.returncode
        except subprocess.TimeoutExpired as error:
            raw = error.stdout or b""
            rc = None
            timed_out = True
        expected = {r["source"]: r for r in batch}
        if len(expected) != len(batch):
            raise ValueError("multiple runnable variants share one source; adapter needs variant support")
        got = {}
        for line in raw.decode("utf-8", errors="replace").splitlines():
            if kind == "static-reftest" and line.startswith("WPT_RESULT\t"):
                _, outcome, source, ref, detail = line.split("\t", 4)
                if source not in expected or ref != expected[source]["reference"]:
                    raise ValueError("reftest result outside manifest batch")
                evidence = {"detail": detail}
                if outcome=="pass" and detail!="exact pixel match": outcome="incomplete"
            elif kind == "offline-testharness" and line.startswith("{"):
                evidence = json.loads(line)
                source, outcome = evidence["path"], evidence["outcome"]
                if source not in expected:
                    raise ValueError("harness result outside manifest batch")
                if outcome == "pass" and (evidence.get("pass_evidence") != "full"
                                          or not evidence.get("assertions_evaluated")):
                    outcome = "incomplete"
                if outcome == "skipped": outcome = "skip"
                if outcome == "error": outcome = "infrastructure"
            else:
                continue
            if outcome not in STATUSES or source in got:
                raise ValueError("unknown or duplicate actual verdict")
            got[source] = dict(outcome=outcome, evidence=evidence)
        for source, value in got.items():
            yield expected[source], value
        missing = [r for r in batch if r["source"] not in got]
        if len(missing) > 1:
            middle = len(missing)//2
            yield from run_batch(missing[:middle], engine, root, kind, timeout)
            yield from run_batch(missing[middle:], engine, root, kind, timeout)
        elif missing:
            if len(batch)>1:
                yield from run_batch(missing, engine, root, kind, timeout)
            else:
                yield missing[0], dict(outcome="timeout" if timed_out else
                    "crash" if rc is not None and rc<0 else "infrastructure",
                    evidence={"exit_status":rc,"reason":"no verdict emitted"})


def select_rows(plan, blocks, shards, shard):
    selected = [r for r in plan
                if not blocks or any(r["block"] == b or r["source"].startswith(b.rstrip("/")+"/")
                                     for b in blocks)]
    if not selected:
        raise ValueError("no official entries in requested block")
    return [r for r in selected if int(r["id"], 16) % shards == shard]


def independent_browser_cases(rows, root, binary, handler, driver_type, timeout, jobs):
    """Stream genuine independent browser cases from bounded host lanes.

    Each lane has its own loopback origin, driver, report token, request log
    and reference cache. The real browser starts a fresh process per case as
    before. We only change scheduling; never test bytes, IDs, or verdicts.
    The caller writes every result before processing the next completed case.
    """
    if jobs == 1:
        with browser_reftest.server(root, handler) as host:
            driver = driver_type(host, binary)
            for row in rows:
                yield row, driver.case(row, timeout)
        return

    local = threading.local()
    scopes = []
    lock = threading.Lock()

    def evaluate(row):
        if not hasattr(local, "driver"):
            scope = browser_reftest.server(root, handler)
            host = scope.__enter__()
            try:
                local.driver = driver_type(host, binary)
            except BaseException:
                scope.__exit__(*sys.exc_info())
                raise
            with lock:
                scopes.append(scope)
        return local.driver.case(row, timeout)

    first_error = None
    try:
        with ThreadPoolExecutor(max_workers=jobs, thread_name_prefix="wpt-case") as pool:
            futures = {pool.submit(evaluate, row): row for row in rows}
            for future in as_completed(futures):
                row = futures[future]
                try:
                    value = future.result()
                except Exception as error:
                    # Preserve the original ID and actual infrastructure
                    # failure, not a missing or optimistic verdict. Raise at
                    # the end as well so workflow failures remain visible.
                    if first_error is None:
                        first_error = error
                    value = dict(outcome="infrastructure",
                        evidence={"reason": "independent native adapter failed",
                                  "error_type": type(error).__name__, "detail": str(error)})
                yield row, value
    finally:
        # Worker threads have joined before loopback services are fully
        # stopped; no shared reporter state can leak across lanes.
        for scope in scopes:
            scope.__exit__(None, None, None)
    if first_error is not None:
        raise RuntimeError("an independent native adapter lane failed") from first_error


def run(args):
    rows = select_rows(read_rows(args.plan), args.block, args.shards, args.shard)
    root = args.root.resolve()
    marker = (root / ".render-revision").read_text().strip()
    if marker != PIN or subprocess.check_output(["git","-C",str(root),"rev-parse","HEAD"],text=True).strip()!=PIN:
        raise ValueError("WPT checkout differs from inventory")
    # A resumed measurement may only reuse actual evidence for the same
    # engine commit, WPT revision, official IDs and exact requested shard.
    # A truncated or duplicate result is an error, not a skipped test.
    append = getattr(args, "resume", False) and args.out.exists()
    if not rows and not append:
        write_rows(args.out, [])
        print("No official IDs in this valid block shard", flush=True)
        return
    if append:
        prior = validate_records({row["id"]: row for row in rows}, [args.out], args.commit)
        rows = [row for row in rows if row["id"] not in prior]
        print(f"resume: {len(prior)} verified result records, {len(rows)} remaining", flush=True)
    with args.out.open("a" if append else "w") as f:
        def report(r, value):
            f.write(json.dumps(dict(id=r["id"],kind=r["kind"],source=r["source"],url=r["url"],
                               block=r["block"],commit=args.commit,revision=PIN,adapter=r["adapter"],**value),
                               ensure_ascii=True,separators=(",",":"))+"\n")
            f.flush()
        for r in rows:
            if not r["adapter"]:
                report(r, dict(outcome="not_run",evidence={"reason":r["reason"]}))
        browser_rows=[r for r in rows if r["adapter"]=="browser-reftest"]
        if args.browser_reftest and browser_rows:
            results=independent_browser_cases(browser_rows,root,args.browser_reftest,None,
                browser_reftest.Driver,args.timeout,getattr(args,"browser_jobs",1))
            for i,(r,value) in enumerate(results):
                report(r,value)
                if i==0 or (i+1)%32==0:
                    print(f"browser-reftest: {i+1}/{len(browser_rows)}",flush=True)
        else:
            for r in browser_rows:
                report(r,dict(outcome="not_run",evidence={"reason":"browser adapter unavailable"}))
        crash_rows=[r for r in rows if r["adapter"]=="browser-crashtest"]
        crash_binary=getattr(args,"browser_crashtest",None)
        if crash_binary and crash_rows:
            results=independent_browser_cases(crash_rows,root,crash_binary,None,
                browser_crashtest.Driver,args.timeout,getattr(args,"browser_jobs",1))
            for i,(r,value) in enumerate(results):
                report(r,value)
                if i==0 or (i+1)%32==0:
                    print(f"browser-crashtest: {i+1}/{len(crash_rows)}",flush=True)
        else:
            for r in crash_rows:
                report(r,dict(outcome="not_run",evidence={"reason":"browser crash adapter unavailable"}))
        harness_rows=[r for r in rows if r["adapter"]=="browser-testharness"]
        if args.browser_testharness and harness_rows:
            results=independent_browser_cases(harness_rows,root,args.browser_testharness,
                browser_testharness.HarnessHandler,browser_testharness.Driver,args.timeout,
                getattr(args,"browser_jobs",1))
            for i,(r,value) in enumerate(results):
                report(r,value)
                if i==0 or (i+1)%32==0:
                    print(f"browser-testharness: {i+1}/{len(harness_rows)}",flush=True)
        else:
            for r in harness_rows:
                report(r,dict(outcome="not_run",evidence={"reason":"browser harness adapter unavailable"}))
        test262_rows=[r for r in rows if r["adapter"]=="browser-test262"]
        if getattr(args,"browser_test262",None) and test262_rows:
            results=independent_browser_cases(test262_rows,root,args.browser_test262,
                browser_test262.Handler,browser_test262.Driver,args.timeout,
                getattr(args,"browser_jobs",1))
            for i,(r,value) in enumerate(results):
                report(r,value)
                if i==0 or (i+1)%32==0:
                    print(f"browser-test262: {i+1}/{len(test262_rows)}",flush=True)
        else:
            for r in test262_rows:
                report(r,dict(outcome="not_run",evidence={"reason":"embedded Test262 native adapter unavailable"}))
        for kind, binary in [("static-reftest", args.reftest),("offline-testharness", args.harness)]:
            subset = [r for r in rows if r["adapter"]==kind]
            if not binary:
                for r in subset:
                    report(r,dict(outcome="not_run",evidence={"reason":"adapter binary unavailable"}))
                continue
            for i in range(0,len(subset),args.batch):
                for r,value in run_batch(subset[i:i+args.batch],binary.resolve(),root,kind,args.timeout):
                    report(r,value)
                if i==0 or i%1024==0:
                    print(f"{kind}: {min(i+args.batch,len(subset))}/{len(subset)}",flush=True)


def validate_records(expected, files, commit):
    evidence = {}
    for path in files:
        for r in read_rows(path):
            if r["revision"] != PIN or r["commit"] != commit:
                raise ValueError("cannot mix engine or WPT revisions")
            original = expected.get(r["id"])
            if not original or any(r[k]!=original[k] for k in ("kind","source","url","block","adapter")):
                raise ValueError("non-manifest result")
            if r["id"] in evidence or r["outcome"] not in STATUSES:
                raise ValueError("duplicate or unknown result")
            if r["outcome"]=="pass" and not r["adapter"]:
                raise ValueError("no adapter can establish a pass")
            if r["outcome"]=="pass" and r["adapter"]=="offline-testharness" and (
                r["evidence"].get("pass_evidence")!="full" or not r["evidence"].get("assertions_evaluated")):
                raise ValueError("vacuous testharness pass")
            if r["outcome"]=="pass" and r["adapter"]=="browser-reftest":
                browser_reftest.validate_pass(original,r["evidence"])
            if r["outcome"]=="pass" and r["adapter"]=="browser-testharness":
                browser_testharness.validate_pass(original,r["evidence"])
            if r["outcome"]=="pass" and r["adapter"]=="browser-test262":
                browser_test262.validate_pass(original,r["evidence"])
            if r["outcome"]=="pass" and r["adapter"]=="browser-crashtest":
                browser_crashtest.validate_pass(original,r["evidence"])
            evidence[r["id"]]=r
    return evidence


def summarize(plan, files, commit):
    expected = {r["id"]:r for r in plan}
    evidence = validate_records(expected, files, commit)
    totals=collections.Counter()
    by_block=collections.defaultdict(collections.Counter)
    by_type=collections.defaultdict(collections.Counter)
    for ident,original in expected.items():
        outcome=evidence.get(ident,{}).get("outcome","not_run")
        for counter in (totals,by_block[original["block"]],by_type[original["kind"]]):
            counter[outcome]+=1
    def stat(counter):
        total=sum(counter.values())
        return dict(total=total,pass_rate_all=counter["pass"]/total if total else 0,
                    outcomes=dict(sorted(counter.items())))
    return dict(engine_commit=commit,wpt_revision=PIN,all_manifest=stat(totals),
                have_result_records=len(evidence),by_type={k:stat(v) for k,v in sorted(by_type.items())},
                by_block={k:stat(v) for k,v in sorted(by_block.items())})


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    subs=parser.add_subparsers(dest="cmd",required=True)
    p=subs.add_parser("index");p.add_argument("--manifest",type=Path,required=True);p.add_argument("--out",type=Path,required=True);p.add_argument("--fetch",action="store_true");p.add_argument("--browser-profile",action="store_true");p.add_argument("--browser-harness-profile",action="store_true");p.add_argument("--browser-test262-profile",action="store_true");p.add_argument("--browser-crashtest-profile",action="store_true")
    p=subs.add_parser("run");p.add_argument("--plan",type=Path,required=True);p.add_argument("--root",type=Path,required=True);p.add_argument("--out",type=Path,required=True);p.add_argument("--commit",required=True);p.add_argument("--block",action="append");p.add_argument("--shards",type=int,default=1);p.add_argument("--shard",type=int,default=0);p.add_argument("--batch",type=int,default=32);p.add_argument("--timeout",type=int,default=150);p.add_argument("--reftest",type=Path);p.add_argument("--harness",type=Path);p.add_argument("--browser-reftest",type=Path);p.add_argument("--browser-testharness",type=Path);p.add_argument("--browser-test262",type=Path);p.add_argument("--browser-crashtest",type=Path);p.add_argument("--browser-jobs",type=int,default=1);p.add_argument("--resume",action="store_true")
    p=subs.add_parser("summarize");p.add_argument("--plan",type=Path,required=True);p.add_argument("--commit",required=True);p.add_argument("--out",type=Path,required=True);p.add_argument("--require-full",action="store_true");p.add_argument("--require-records",action="store_true");p.add_argument("results",nargs="*",type=Path)
    args=parser.parse_args()
    if args.cmd=="index":
        if args.fetch: print("manifest sha256",fetch(args.manifest))
        rows=index(json.loads(args.manifest.read_text()),args.browser_profile,args.browser_harness_profile,args.browser_test262_profile,args.browser_crashtest_profile)
        write_rows(args.out,rows)
        print("official manifest variants",len(rows),"by type",dict(collections.Counter(r["kind"] for r in rows)))
    elif args.cmd=="run":
        if not 0<=args.shard<args.shards or args.batch<1 or not 1<=args.browser_jobs<=8:parser.error("invalid shard/batch/browser jobs")
        run(args)
    else:
        summary=summarize(list(read_rows(args.plan)),args.results,args.commit)
        args.out.write_text(json.dumps(summary,indent=2)+"\n")
        print(summary["all_manifest"])
        if args.require_records and summary["have_result_records"]!=summary["all_manifest"]["total"]:
            print("Incomplete official accounting: one or more manifest records are missing.")
            return 1
        if args.require_full and summary["all_manifest"]["outcomes"].get("pass",0)!=summary["all_manifest"]["total"]:
            return 1
    return 0
if __name__=="__main__":
    raise SystemExit(main())
