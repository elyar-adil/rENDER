"""Real native WPT crash-test navigation and paint checkpoints.

Unsupported generated/secure/dynamic contexts remain not-run or unsupported.
A pass requires the original document, the genuine load and paint checkpoint,
and a completed test-wait handshake where required; it is not an API pass.
"""
import re

import browser_reftest


def metadata(kind, source, url, data):
    if kind != "crashtest":
        return None, "not a browser crashtest"
    if not browser_reftest.supported_document(url) or browser_reftest.safe_path(url) != source:
        return None, "non-HTML, generated, substituted, or dynamic test URL"
    if len(data) != 2 or not isinstance(data[1], dict):
        return None, "unknown crashtest metadata"
    meta = data[1]
    if meta.get("testdriver") or any(k not in ("timeout", "testdriver") for k in meta):
        return None, "testdriver or unsupported crashtest context"
    if meta.get("timeout") not in (None, "long"):
        return None, "unknown crash test timeout"
    return {"long_timeout": meta.get("timeout") == "long"}, None


class Driver(browser_reftest.Driver):
    audit_argument = "--wpt-crashtest"
    evidence_key = "crashtest_evidence"

    def case(self, row, timeout):
        limit = max(timeout, 60) if row["browser_crashtest"]["long_timeout"] else min(timeout, 15)
        status, _, checkpoint = self.capture(row["url"], limit)
        if status != "ok":
            return dict(outcome=status, evidence=checkpoint)
        evidence = dict(checkpoint=checkpoint, viewport=list(browser_reftest.VIEWPORT),
                        pass_evidence="full")
        # A successful but partial script execution cannot demonstrate that
        # the requested crash scenario actually ran.
        if not valid_checkpoint(row, evidence):
            return dict(outcome="incomplete", evidence=dict(evidence, pass_evidence="incomplete"))
        return dict(outcome="pass", evidence=evidence)


def valid_checkpoint(original, evidence):
    page = evidence.get("checkpoint", {})
    ev = page.get("crashtest_evidence") or {}
    final = page.get("final_url")
    png_hash = page.get("pixel_sha256")
    queued = page.get("scripts_queued")
    return (
        original.get("kind") == "crashtest"
        and original.get("adapter") == "browser-crashtest"
        and isinstance(original.get("browser_crashtest"), dict)
        and evidence.get("pass_evidence") == "full"
        and evidence.get("viewport") == list(browser_reftest.VIEWPORT)
        and isinstance(final, str)
        and browser_reftest.normalized_url(final) == browser_reftest.normalized_url(original["url"])
        and isinstance(png_hash, str) and re.fullmatch(r"[a-f0-9]{64}", png_hash) is not None
        and page.get("ready_state") == "complete" and page.get("timed_out") is False
        and page.get("load_and_paint_checkpoint") is True
        and page.get("original_document_request") is True
        and page.get("dom_elements", 0) > 0 and page.get("requests", 0) > 0
        and page.get("bad_requests") == [] and page.get("exit_status") == 0
        and type(queued) is int and queued >= 0
        and type(page.get("completed_script_tasks")) is int
        and page["completed_script_tasks"] == queued
        and type(page.get("scripts_executed")) is int
        and 0 <= page["scripts_executed"] <= queued
        and all(page.get(k) == 0 for k in ("css_errors", "scripts_failed", "scripts_threw",
                                          "images_failed", "font_failures"))
        and ev.get("waiting") is False
        and type(ev.get("rendered_event_dispatched")) is bool
        and all(ev.get(k) == 0 for k in ("diagnostics", "document_errors", "blocked_file_fonts"))
    )


def validate_pass(original, evidence):
    if not valid_checkpoint(original, evidence):
        raise ValueError("crashtest pass without exact native load and paint checkpoint")
