"""Mutant schemata runner: compiles non-overlapping mutants together behind a runtime DRAGOON_MUTANT switch."""

import atexit
import collections
import concurrent.futures
import ctypes
import hashlib
import json
import os
import pathlib
import queue
import re
import signal
import subprocess
import sys
import threading
import time

HELPER_MARKER = "fn __dragoon_mutant() -> u32"
HELPER_CODE = """
#[doc(hidden)]
#[allow(dead_code, missing_docs)]
#[inline]
pub(crate) fn __dragoon_mutant() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        std::env::var("DRAGOON_MUTANT").ok().and_then(|s| s.parse().ok()).unwrap_or(0)
    })
}
"""

C_HELPER_MARKER = "__dragoon_mutant_c(void)"
C_HELPER_CODE = """
#include <stdlib.h>
static inline unsigned __dragoon_mutant_c(void) {
    static int id = -1;
    if (id < 0) {
        const char *s = getenv("DRAGOON_MUTANT");
        id = s ? atoi(s) : 0;
    }
    return (unsigned)id;
}
"""

INTERP_ONLY = [
    "interp",
    "random_plain",
    "random_pinned",
    "links",
    "operations",
    "fma_rounds_once",
    "nans_both_rules",
    "vector_ops_and_helpers",
    "no_executable_memory_anywhere",
    "custom_superinstruction_hook",
    "custom_chain_2op_and_3op",
    "schedule_preserves_load_before_store",
    "fast_window_load_and_store",
    "range_check_piece_boundaries",
    "large_region_check_load_no_i16_panic",
    "dirty_marks_cross_block_beyond_zero",
    "tables_check_two_mark_limit",
    "fwiden_edge_cases_and_two_nans",
    "cross_block_writeback_coalescing",
    "ras_call_return_and_invalidation_limit",
    "hook_call_ranges_partial_sync_and_original",
    "tables2_v_off_and_standalone_tables2",
    "interpreter_names_no_guest",
]

TARGET_PRIORITY = {
    "lib": 0,
    "rules": 1,
    "known": 2,
    "forward": 3,
    "checks": 4,
    "vectors": 5,
    "header": 6,
    "engine": 7,
    "mips": 8,
    "ppc": 9,
    "cores": 10,
    "random": 11,
}


def test_plan(name, file_spec):
    """Returns (crates, want_lib_for_all, test_names, only_args) matching mutants.py."""
    crate, rel = file_spec.split("/", 1)
    crates = list(
        {
            "cranelift": [crate, "mips", "ppc"],
            "x64": [crate, "mips", "ppc", "arm64"],
            "interp": [crate, "mips", "ppc"],
            "runtime": ["cranelift", "x64", "mips", "ppc"],
            "ir": ["ir", "x64", "arm64"],
            "engine": ["ppc"],
        }.get(crate, [crate])
    )
    if "data arena" in name:
        crates = ["interp"]
    if rel in ("builder", "checks", "polls", "shape", "signed"):
        crates += ["mips", "ppc"]
    test = {"engine": "engine", "capi": "header"}.get(crate, "random")
    tests = {test}
    want_lib = rel in ("shape", "heaps", "hash", "asm", "icp")
    if "ir" in crates:
        tests |= {"checks", "forward", "rules"}
    if "x64" in crates:
        tests.add("vectors")
    if "interp" in crates:
        tests |= {"vectors", "engine"}
    if "wasm" in crates:
        tests |= {"mips", "ppc"}
    if "arm64" in crates:
        tests.add("known")
    if any(
        w in name
        for w in [
            "claims a place",
            "pieces of",
            "a hooked instruction",
            "nobody counts",
            "nobody has",
            "nobody looks there",
            "quick",
            "does not look",
            "uncount",
            "compile_hook",
            "clean leave",
        ]
    ):
        tests.add("engine")
    if (
        "whole table" in name
        or "x64: margin" in name
        or " among " in name
        or "fast store" in name
        or "pipe " in name
        or "unmerged" in name
        or "mtmsr" in name
        or "marks " in name
        or "low memory" in name
        or "guarded faulting" in name
        or "guarded cold" in name
        or "leave_on_fault" in name
        or "Why::Fault" in name
        or "(no bug in x64)" == name
    ):
        crates.append("capi")
        tests.add("header")
    if rel in ("seen", "regions"):
        crates.append("engine")
        want_lib = True
    if rel in ("os", "faults", "exits", "layout"):
        crates.append("runtime")
        want_lib = True
    if "others can" in name:
        tests.add("cores")
    only = {
        "cranelift": ["--skip", "x64", "--skip", "interp"],
        "x64": ["--skip", "cranelift", "--skip", "interp"],
        "interp": list(INTERP_ONLY),
    }.get(crate, [])
    seen = set()
    uniq_crates = []
    for c in crates:
        if c not in seen:
            seen.add(c)
            uniq_crates.append(c)
    return uniq_crates, want_lib, sorted(tests), only


def balanced(s):
    stack = []
    pairs = {")": "(", "]": "[", "}": "{"}
    i = 0
    in_str = False
    while i < len(s):
        c = s[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            if c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str = True
        elif c == "'":
            if i + 2 < len(s) and s[i + 1] == "\\":
                j = s.find("'", i + 2)
                if j > 0 and j - i <= 6:
                    i = j + 1
                    continue
            elif i + 2 < len(s) and s[i + 2] == "'":
                i += 3
                continue
        elif c in "([{":
            stack.append(c)
        elif c in ")]}":
            if not stack or stack[-1] != pairs[c]:
                return False
            stack.pop()
        i += 1
    return not stack and not in_str


def split_top_level(s, sep):
    depth = 0
    in_str = False
    i = 0
    n = len(sep)
    while i <= len(s) - n:
        c = s[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            if c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str = True
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
        elif depth == 0 and s[i : i + n] == sep:
            return i
        i += 1
    return -1


def trim_common_boundary(old, new):
    """Trim common prefix/suffix only at safe Rust syntactic boundaries."""
    n = min(len(old), len(new))
    p = 0
    while p < n and old[p] == new[p]:
        p += 1
    safe_p = 0
    for i in range(1, p + 1):
        ch = old[i - 1]
        prev = old[:i]
        nxt_o = old[i:]
        nxt_n = new[i:]
        if prev.endswith((":", "-", ".", "=", "!", "<", ">", "&", "|")) and (
            (nxt_o and nxt_o[0] in ":>.=&|") or (nxt_n and nxt_n[0] in ":>.=&|")
        ):
            continue
        if ch in "([{,;\n":
            safe_p = i
        elif ch in " \t":
            stripped = prev.rstrip(" \t")
            # Never split after `==`, `!=`, `<=`, `>=`, `::`, `let`, `const`, `fn`, etc.
            if stripped.endswith(("==", "!=", "<=", ">=", "::")):
                continue
            if stripped.endswith(
                ("(", "[", "{", ",", ";", "=", "=>", ":", "&&", "||", " in", " if", " while", " return", " else", " match")
            ) or stripped in ("in", "if", "while", "return", "else", "match"):
                if not re.search(r"\b(let|mut|const|static|fn|pub|for)\s*$", stripped):
                    safe_p = i
    prefix = old[:safe_p]
    ro, rn = old[safe_p:], new[safe_p:]

    m = min(len(ro), len(rn))
    s = 0
    while s < m and ro[len(ro) - 1 - s] == rn[len(rn) - 1 - s]:
        s += 1
    safe_s = 0
    for j in range(1, s + 1):
        suf = ro[len(ro) - j :]
        ch = suf[0]
        if ch in ")]},\n":
            safe_s = j
        elif ch == ";":
            # Only trim trailing `;` if the remaining mutated core isn't a `let` statement!
            rem_o = ro[: len(ro) - j].lstrip()
            rem_n = rn[: len(rn) - j].lstrip()
            if not rem_o.startswith("let ") and not rem_n.startswith("let "):
                safe_s = j
        elif ch in " \t":
            lst = suf.lstrip(" \t")
            if lst.startswith(("{", "}", ")", "]", ",", ";", "&&", "||", "else", "//", "/*")):
                safe_s = j
            elif len(ro) > j and ro[len(ro) - j - 1] in ";\n":
                safe_s = j
    suffix = ro[len(ro) - safe_s :] if safe_s else ""
    co = ro[: len(ro) - safe_s] if safe_s else ro
    cn = rn[: len(rn) - safe_s] if safe_s else rn
    return prefix, co, cn, suffix


def _rewrite_core(mid, old, new, before="", after=""):
    M = f"crate::__dragoon_mutant() == {mid}"
    notM = f"crate::__dragoon_mutant() != {mid}"
    so, sn = old.strip(), new.strip()
    lead = old[: len(old) - len(old.lstrip())]
    trail = old[len(old.rstrip()) :]
    prev_ch = before.rstrip()[-1:] if before.rstrip() else ""
    next_tok = after.lstrip()

    if re.match(r"^(pub(\([^)]*\))?\s+)?(const|static|fn|struct|enum|type|trait|impl)\b", so):
        return None
    if so.startswith("if let ") or sn.startswith("if let ") or so.startswith("while let "):
        return None
    if before.rstrip().endswith(("::", "let", "mut", "matches!(")):
        return None

    # .filter(|_| COND) deleted -> .filter(|_| if M { true } else { COND })
    mf = re.match(r"^\.filter\(\|_\|(.+)\)$", so, re.S)
    if mf and sn == "" and balanced(mf.group(1).strip()):
        return f"{lead}.filter(|_| if {M} {{ true }} else {{ {mf.group(1).strip()} }}){trail}"

    if so.startswith(".") or prev_ch == ".":
        return None

    # Match guard only: `if G1 =>` -> `if G2 =>`
    mg_o = re.match(r"^if\s+(.+?)\s*=>$", so, re.S)
    mg_n = re.match(r"^if\s+(.+?)\s*=>$", sn, re.S)
    if mg_o and mg_n and balanced(mg_o.group(1)) and balanced(mg_n.group(1)):
        return f"{lead}if (if {M} {{ {mg_n.group(1)} }} else {{ {mg_o.group(1)} }}) =>{trail}"

    # Match arm
    ao = split_top_level(so, "=>")
    if ao >= 0:
        po, bo = so[:ao].strip(), so[ao + 2 :].strip()
        comma_o = bo.endswith(",")
        if comma_o:
            bo = bo[:-1].rstrip()
        if sn == "":
            if (comma_o or bo.endswith("}")) and balanced(bo):
                gi = split_top_level(po, " if ")
                c = "," if comma_o else ""
                if gi >= 0:
                    arm = f"{po[:gi]} if ({po[gi + 4:]}) && ({notM}) => {bo}{c}"
                else:
                    arm = f"{po} if {notM} => {bo}{c}"
                return f"{lead}{arm}{trail}"
            return None
        an = split_top_level(sn, "=>")
        if an < 0:
            return None
        pn, bn = sn[:an].strip(), sn[an + 2 :].strip()
        comma_n = bn.endswith(",")
        if comma_n:
            bn = bn[:-1].rstrip()
        if po == pn and balanced(bo) and balanced(bn):
            c = "," if comma_o else ""
            return f"{lead}{po} => if {M} {{ {bn} }} else {{ {bo} }}{c}{trail}"
        if (comma_o or bo.endswith("}")) and balanced(bo) and balanced(bn) and "=>" not in bn:
            def add_guard(pat, cond):
                gi = split_top_level(pat, " if ")
                if gi >= 0:
                    return f"{pat[:gi]} if ({pat[gi + 4:]}) && ({cond})"
                return f"{pat} if {cond}"

            c_o = "," if comma_o else ""
            c_n = "," if comma_n else ("," if comma_o else "")
            arm_n = f"{add_guard(pn, M)} => {bn}{c_n}"
            arm_o = f"{add_guard(po, notM)} => {bo}{c_o}"
            return f"{lead}{arm_n}\n{lead}{arm_o}{trail}"
        if (comma_o or bo.endswith("}")) and sn.endswith(so):
            extra = sn[: -len(so)].strip()
            ae = split_top_level(extra, "=>")
            if ae >= 0:
                pe, be = extra[:ae].strip(), extra[ae + 2 :].strip()
                gi = split_top_level(pe, " if ")
                gpe = f"{pe[:gi]} if ({pe[gi + 4:]}) && ({M})" if gi >= 0 else f"{pe} if {M}"
                return f"{lead}{gpe} => {be}\n{lead}{so}{trail}"
        return None

    # `if COND {` -> `{`
    m_o = re.match(r"^if\s+(.+)\{$", so, re.S)
    if m_o and sn == "{":
        co = m_o.group(1).strip()
        if not co.startswith("let ") and balanced(co):
            return f"{lead}if (if {M} {{ true }} else {{ {co} }}) {{{trail}"

    # `if` / `else if` / `while` header (with or without trailing `{`)
    m_o = re.match(r"^(else\s+if|if|while)\s+(.+?)(\s*\{)?$", so, re.S)
    m_n = re.match(r"^(else\s+if|if|while)\s+(.+?)(\s*\{)?$", sn, re.S)
    if m_o and m_n and m_o.group(1) == m_n.group(1) and bool(m_o.group(3)) == bool(m_n.group(3)):
        co, cn = m_o.group(2).strip(), m_n.group(2).strip()
        if not co.startswith("let ") and not cn.startswith("let ") and "{" not in co and "{" not in cn and balanced(co) and balanced(cn):
            brace = m_o.group(3) or ""
            return f"{lead}{m_o.group(1)} (if {M} {{ {cn} }} else {{ {co} }}){brace}{trail}"

    # `for` header
    m_o = re.match(r"^for\s+(.+?)\s+in\s+(.+)\{$", so, re.S)
    m_n = re.match(r"^for\s+(.+?)\s+in\s+(.+)\{$", sn, re.S)
    if m_o and m_n and m_o.group(1) == m_n.group(1):
        eo, en = m_o.group(2).strip(), m_n.group(2).strip()
        if balanced(eo) and balanced(en):
            return f"{lead}for {m_o.group(1)} in (if {M} {{ {en} }} else {{ {eo} }}) {{{trail}"

    # `let PAT = RHS;`
    m_o = re.match(r"^let\s+([^=]+?)\s*=\s*(.+);$", so, re.S)
    m_n = re.match(r"^let\s+([^=]+?)\s*=\s*(.+);$", sn, re.S)
    if m_o and m_n and m_o.group(1).strip() == m_n.group(1).strip():
        ro, rn = m_o.group(2).strip(), m_n.group(2).strip()
        if balanced(ro) and balanced(rn) and split_top_level(ro, ";") < 0 and split_top_level(rn, ";") < 0:
            return f"{lead}let {m_o.group(1).strip()} = if {M} {{ {rn} }} else {{ {ro} }};{trail}"

    # Boolean operator prefix / suffix
    for op, ident in (("&&", "true"), ("||", "false")):
        if so.startswith(op + " ") and sn == "":
            eo = so[len(op) :].strip()
            if balanced(eo):
                return f"{lead}{op} (if {M} {{ {ident} }} else {{ {eo} }}){trail}"
        if so.startswith(op + " ") and sn.startswith(op + " "):
            eo, en = so[len(op) :].strip(), sn[len(op) :].strip()
            if balanced(eo) and balanced(en):
                return f"{lead}{op} (if {M} {{ {en} }} else {{ {eo} }}){trail}"
        if so.endswith(" " + op) and sn == "":
            eo = so[: -len(op)].strip()
            if balanced(eo):
                return f"{lead}(if {M} {{ {ident} }} else {{ {eo} }}) {op}{trail}"
        if so.startswith(op + " ") and so.endswith("{") and sn == "{":
            eo = so[len(op) : -1].strip()
            if balanced(eo):
                return f"{lead}{op} (if {M} {{ {ident} }} else {{ {eo} }}) {{{trail}"

    # Struct field `name: expr` (with or without trailing comma; never match `::` path separator!)
    m_o = re.match(r"^([a-zA-Z_][a-zA-Z0-9_]*)\s*:(?!:)\s*(.+?)(,?)$", so, re.S)
    m_n = re.match(r"^([a-zA-Z_][a-zA-Z0-9_]*)\s*:(?!:)\s*(.+?)(,?)$", sn, re.S)
    if m_o and m_n and m_o.group(1) == m_n.group(1) and m_o.group(3) == m_n.group(3):
        eo, en = m_o.group(2).strip(), m_n.group(2).strip()
        if balanced(eo) and balanced(en) and split_top_level(eo, ",") < 0 and split_top_level(en, ",") < 0:
            c = m_o.group(3)
            return f"{lead}{m_o.group(1)}: if {M} {{ {en} }} else {{ {eo} }}{c}{trail}"

    # Statement insertion (`so == ""`)
    if so == "" and sn != "" and (sn.endswith(";") or sn.endswith("}")) and balanced(sn):
        if not re.match(r"^let\s+(?!_)", sn):
            return f"{lead}if {M} {{ {sn} }}{trail}"

    # Complete `if COND { A } else { B }` expression
    if (
        so.startswith("if ")
        and " else " in so
        and so.endswith("}")
        and sn != ""
        and not next_tok.startswith("else")
        and balanced(so)
        and balanced(sn)
    ):
        return f"{lead}(if {M} {{ {sn} }} else {{ {so} }}){trail}"

    # Statement(s) ending in `;` or `}`
    if (
        (so.endswith(";") or so.endswith("}"))
        and not so.startswith("else")
        and balanced(so)
        and (sn == "" or ((sn.endswith(";") or sn.endswith("}")) and balanced(sn)))
    ):
        if not re.match(r"^let\s+(?!_)", so) and not (so.endswith("}") and next_tok.startswith("else")):
            if so.endswith("}") and prev_ch in ("=", "(", ",", ":", ">", "{", "[") and sn != "":
                return f"{lead}(if {M} {{ {sn} }} else {{ {so} }}){trail}"
            return f"{lead}if {M} {{ {sn} }} else {{ {so} }}{trail}"

    # Standalone expression
    if (
        so != ""
        and sn != ""
        and not so.startswith(("if ", "else", "while ", "for ", "match ", "let "))
        and "{ .. }" not in so
        and not (next_tok.startswith("(") and re.search(r"\.[a-zA-Z_][a-zA-Z0-9_]*$", so))
        and balanced(so)
        and balanced(sn)
    ):
        co, cn = so.endswith(","), sn.endswith(",")
        if co and cn:
            eo, en = so[:-1].rstrip(), sn[:-1].rstrip()
            if split_top_level(eo, ",") < 0 and split_top_level(en, ",") < 0:
                return f"{lead}(if {M} {{ {en} }} else {{ {eo} }}),{trail}"
        if (
            not co
            and not cn
            and split_top_level(so, ";") < 0
            and split_top_level(sn, ";") < 0
            and split_top_level(so, ",") < 0
            and split_top_level(sn, ",") < 0
        ):
            return f"{lead}(if {M} {{ {sn} }} else {{ {so} }}){trail}"

    return None


def schema_rewrite_rust(mid, old, new, full_text, spans):
    """Returns (target_spans, replacements) or None. Tries direct rewrite first, then safe boundary trim, then line expansion."""
    pos0 = spans[0][0]
    before0 = full_text[max(0, pos0 - 40) : pos0]
    after0 = full_text[spans[0][1] : spans[0][1] + 40]
    res = _rewrite_core(mid, old, new, before0, after0)
    if res is not None:
        return spans, [res] * len(spans)
    p, co, cn, s = trim_common_boundary(old, new)
    if p or s:
        res_t = _rewrite_core(mid, co, cn, before0 + p, s + after0)
        if res_t is not None:
            rep = f"{p}{res_t}{s}"
            return spans, [rep] * len(spans)

    # Expand each occurrence to its enclosing line(s) and retry!
    exp_spans = []
    exp_reps = []
    for a, b in spans:
        ls = full_text.rfind("\n", 0, a) + 1
        le = full_text.find("\n", b)
        if le < 0:
            le = len(full_text)
        line_old = full_text[ls:le]
        line_new = full_text[ls:a] + new + full_text[b:le]
        ebefore = full_text[max(0, ls - 40) : ls]
        eafter = full_text[le : le + 40]
        r = _rewrite_core(mid, line_old, line_new, ebefore, eafter)
        if r is None:
            p2, co2, cn2, s2 = trim_common_boundary(line_old, line_new)
            if p2 or s2:
                r2 = _rewrite_core(mid, co2, cn2, ebefore + p2, s2 + eafter)
                if r2 is not None:
                    r = f"{p2}{r2}{s2}"
        if r is None:
            return None
        exp_spans.append((ls, le))
        exp_reps.append(r)
    return exp_spans, exp_reps


def schema_rewrite_c(mid, old, new, full_text, spans):
    """Simple C mutant schemata using __dragoon_mutant_c() == mid."""
    M = f"__dragoon_mutant_c() == {mid}"
    p, co, cn, s = trim_common_boundary(old, new)
    so, sn = co.strip(), cn.strip()
    lead = co[: len(co) - len(co.lstrip())]
    trail = co[len(co.rstrip()) :]

    # Inside macro definitions with backslash continuations -> fallback (safe).
    if "\\" in old or "\\" in new:
        return None

    # 1. C `if (COND1) {` -> `if (COND2) {`
    m_o = re.match(r"^if\s*\((.+)\)\s*\{$", so, re.S)
    m_n = re.match(r"^if\s*\((.+)\)\s*\{$", sn, re.S)
    if m_o and m_n and balanced(m_o.group(1)) and balanced(m_n.group(1)):
        rep = f"{p}{lead}if (({M}) ? ({m_n.group(1)}) : ({m_o.group(1)})) {{{trail}{s}"
        return spans, [rep] * len(spans)

    # 2. C variable declaration `TYPE name = RHS1;` -> `TYPE name = RHS2;`
    m_o = re.match(r"^([a-zA-Z_][a-zA-Z0-9_\s\*]+?\s+[a-zA-Z_][a-zA-Z0-9_]*)\s*=\s*(.+);$", so, re.S)
    m_n = re.match(r"^([a-zA-Z_][a-zA-Z0-9_\s\*]+?\s+[a-zA-Z_][a-zA-Z0-9_]*)\s*=\s*(.+);$", sn, re.S)
    if m_o and m_n and m_o.group(1).strip() == m_n.group(1).strip():
        ro, rn = m_o.group(2).strip(), m_n.group(2).strip()
        if balanced(ro) and balanced(rn) and ";" not in ro and ";" not in rn:
            rep = f"{p}{lead}{m_o.group(1).strip()} = ({M}) ? ({rn}) : ({ro});{trail}{s}"
            return spans, [rep] * len(spans)

    # 3. C statement(s) ending in `;`
    if so.endswith(";") and balanced(so) and (sn == "" or (sn.endswith(";") and balanced(sn))):
        rep = f"{p}{lead}if ({M}) {{ {sn} }} else {{ {so} }}{trail}{s}"
        return spans, [rep] * len(spans)

    # 4. C expression
    if so and sn and balanced(so) and balanced(sn) and ";" not in so and ";" not in sn and "{" not in so:
        rep = f"{p}{lead}(({M}) ? ({sn}) : ({so})){trail}{s}"
        return spans, [rep] * len(spans)

    return None


def bug_sig(file_spec, old, new):
    return hashlib.sha1(f"{file_spec}\0{old}\0{new}".encode()).hexdigest()[:16]


def src_rel(file_spec):
    crate, rel = file_spec.split("/", 1)
    return f"crates/dragoon-{crate}/{rel}" if rel.startswith("c/") else f"crates/dragoon-{crate}/src/{rel}.rs"


def sync_workspace(root, built, schema_dir):
    """Incrementally sync workspace sources into schema_dir, preserving Cargo mtimes & target."""
    schema_dir.mkdir(parents=True, exist_ok=True)
    target_dst = schema_dir / "target"
    if not target_dst.exists() and built.exists():
        subprocess.run(["cp", "-a", "--reflink=auto", built, target_dst], check=True)

    for top in ("Cargo.toml", "Cargo.lock"):
        src = root / top
        dst = schema_dir / top
        if src.exists():
            data = src.read_bytes()
            if not dst.exists() or dst.read_bytes() != data:
                dst.write_bytes(data)

    for tree in ("crates", "docs"):
        src_tree = root / tree
        dst_tree = schema_dir / tree
        if not src_tree.exists():
            continue
        seen_rel = set()
        for dirpath, dirnames, filenames in os.walk(src_tree):
            dirnames[:] = [d for d in dirnames if d != "target"]
            rel_dir = pathlib.Path(dirpath).relative_to(src_tree)
            out_dir = dst_tree / rel_dir
            out_dir.mkdir(parents=True, exist_ok=True)
            for fn in filenames:
                rel_p = rel_dir / fn
                seen_rel.add(rel_p)
                s_file = pathlib.Path(dirpath) / fn
                d_file = out_dir / fn
                data = s_file.read_bytes()
                if tree == "crates" and len(rel_p.parts) == 3 and rel_p.parts[1] == "src" and rel_p.parts[2] == "lib.rs":
                    text = data.decode("utf-8")
                    if HELPER_MARKER not in text:
                        text = text + ("\n" if not text.endswith("\n") else "") + HELPER_CODE
                        data = text.encode("utf-8")
                elif tree == "crates" and rel_p == pathlib.Path("dragoon-interp/c/ops.h"):
                    text = data.decode("utf-8")
                    if C_HELPER_MARKER not in text:
                        text = C_HELPER_CODE + "\n" + text
                        data = text.encode("utf-8")
                if not d_file.exists() or d_file.read_bytes() != data:
                    d_file.write_bytes(data)
        for dirpath, dirnames, filenames in os.walk(dst_tree, topdown=False):
            rel_dir = pathlib.Path(dirpath).relative_to(dst_tree)
            for fn in filenames:
                if (rel_dir / fn) not in seen_rel:
                    (pathlib.Path(dirpath) / fn).unlink()
            if rel_dir != pathlib.Path(".") and not any(pathlib.Path(dirpath).iterdir()):
                pathlib.Path(dirpath).rmdir()


def load_cache(path):
    if path.exists():
        try:
            data = json.loads(path.read_text())
            if isinstance(data, dict):
                data.setdefault("incompatible", [])
                data.setdefault("killers", {})
                return data
        except Exception:
            pass
    return {"incompatible": [], "killers": {}}


def save_cache(path, cache):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(cache, indent=1, sort_keys=True))
    tmp.replace(path)


def compile_wave(schema_dir, environment, crates_needed, want_lib_crates, tests_needed, jobs=None):
    """Compile all needed test binaries for this wave, returning (ok, exes, errors_by_file, error_crates)."""
    cmd = ["cargo", "test", "--no-run", "--offline", "--message-format=json"]
    if jobs is not None:
        cmd.append(f"-j{jobs}")
    for c in sorted(crates_needed):
        cmd.append(f"-pdragoon-{c}")
    if want_lib_crates:
        cmd.append("--lib")
    for t in sorted(tests_needed):
        cmd.extend(["--test", t])
    env = environment | {"CARGO_TARGET_DIR": str(schema_dir / "target")}
    proc = subprocess.run(cmd, cwd=schema_dir, capture_output=True, text=True, env=env)
    exes = {}
    errors = collections.defaultdict(list)
    error_crates = set()
    for line in proc.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        reason = msg.get("reason")
        if reason == "compiler-artifact":
            exe = msg.get("executable")
            prof = msg.get("profile") or {}
            tgt = msg.get("target") or {}
            if exe and prof.get("test"):
                manifest = msg.get("manifest_path", "")
                pkg = pathlib.Path(manifest).parent.name if manifest else ""
                kinds = tgt.get("kind") or []
                kind = "lib" if "lib" in kinds else (kinds[0] if kinds else "")
                tname = tgt.get("name", "")
                exes[(pkg, kind, tname)] = pathlib.Path(exe)
        elif reason == "compiler-message":
            m = msg.get("message") or {}
            if m.get("level") == "error":
                manifest = msg.get("manifest_path", "")
                if manifest:
                    error_crates.add(pathlib.Path(manifest).parent.name)
                for sp in m.get("spans") or []:
                    fn = sp.get("file_name")
                    if fn:
                        errors[fn].append((sp.get("line_start", 0), sp.get("line_end", 0)))
    # Also detect C compiler errors from build.rs stderr output (e.g. `c/interp.c:123: error:`).
    if proc.returncode != 0:
        for m in re.finditer(r"(c/[a-zA-Z0-9_.\-]+):(\d+):(?:\d+:)?\s*error:", proc.stderr + proc.stdout):
            errors[f"crates/dragoon-interp/{m.group(1)}"].append((int(m.group(2)), int(m.group(2))))
            error_crates.add("dragoon-interp")
    return proc.returncode == 0, exes, errors, error_crates


def apply_wave_files(schema_dir, orig_texts, wave_items):
    """Apply non-overlapping schema edits for wave_items. Returns per-relpath line ranges [(l0, l1, mid)]."""
    by_rel = collections.defaultdict(list)
    for item in wave_items:
        by_rel[item["rel"]].append(item)

    line_map = {}
    for rel, items in by_rel.items():
        text = orig_texts[rel]
        edits = []
        for item in items:
            for (a, b), rep in zip(item["spans"], item["reps"]):
                edits.append((a, b, rep, item["mid"]))
        edits.sort(key=lambda e: e[0])
        out = []
        cur = 0
        cur_line = 1
        ranges = []
        for a, b, rep, mid in edits:
            chunk = text[cur:a]
            out.append(chunk)
            cur_line += chunk.count("\n")
            start_line = cur_line
            out.append(rep)
            cur_line += rep.count("\n")
            ranges.append((start_line, cur_line, mid))
            cur = b
        out.append(text[cur:])
        new_text = "".join(out)
        dst = schema_dir / rel
        if dst.read_text() != new_text:
            dst.write_text(new_text)
        line_map[rel] = ranges
    return line_map


def restore_files(schema_dir, orig_texts, rels):
    for rel in rels:
        dst = schema_dir / rel
        orig = orig_texts[rel]
        if dst.read_text() != orig:
            dst.write_text(orig)


_ACTIVE_PIDS = set()
_ACTIVE_LOCK = threading.Lock()
_LIBC = ctypes.CDLL("libc.so.6") if sys.platform.startswith("linux") else None


def _kill_all_children(*_args):
    with _ACTIVE_LOCK:
        pids = list(_ACTIVE_PIDS)
    for pid in pids:
        try:
            os.killpg(pid, signal.SIGKILL)
        except OSError:
            pass


atexit.register(_kill_all_children)


def _child_setup():
    os.setsid()
    if _LIBC is not None:
        _LIBC.prctl(1, signal.SIGKILL)  # PR_SET_PDEATHSIG


def run_binary(exe, args, cwd, env, timeout):
    proc = subprocess.Popen(
        [str(exe), *args],
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        preexec_fn=_child_setup,
        env=env,
    )
    with _ACTIVE_LOCK:
        _ACTIVE_PIDS.add(proc.pid)
    try:
        out, _ = proc.communicate(timeout=timeout)
        return proc.returncode, out
    except subprocess.TimeoutExpired as e:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
            proc.wait()
        partial = e.output.decode("utf-8", "replace") if isinstance(e.output, bytes) else (e.output or "")
        return None, partial
    finally:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
            proc.wait()
        with _ACTIVE_LOCK:
            _ACTIVE_PIDS.discard(proc.pid)


FAILED_RE = re.compile(r"^test (\S+) \.\.\. FAILED$", re.M)
STARTED_RE = re.compile(r"test (\S+) \.\.\. $")


def matching_targets(exes, name, file_spec):
    crates, want_lib, tests, only = test_plan(name, file_spec)
    own_crate = file_spec.split("/", 1)[0]
    crate_rank = {f"dragoon-{c}": i for i, c in enumerate(crates)}
    want_pkgs = set(crate_rank)
    want_tests = set(tests)
    found = []
    for (pkg, kind, tname), exe in exes.items():
        if pkg not in want_pkgs:
            continue
        if kind == "lib" and want_lib:
            found.append((pkg, kind, tname, exe))
        elif kind == "test" and tname in want_tests:
            found.append((pkg, kind, tname, exe))
    found.sort(
        key=lambda x: (
            0 if x[0] == f"dragoon-{own_crate}" else 1,
            TARGET_PRIORITY.get(x[2] if x[1] == "test" else "lib", 50),
            crate_rank.get(x[0], 99),
            x[2],
        )
    )
    return found, only


def run(root, work, built, environment, bugs, clean, fallback_attempt, fallback_worker, use_cache=True):
    def _on_term(signum, _frame):
        _kill_all_children()
        sys.exit(128 + signum)

    if threading.current_thread() is threading.main_thread():
        signal.signal(signal.SIGTERM, _on_term)
    schema_dir = work / "schema"
    cache_path = work / "cache.json"
    cache = load_cache(cache_path) if use_cache else {"incompatible": [], "killers": {}}
    incompat = set(cache["incompatible"])
    killers = cache["killers"]
    cache_lock = threading.Lock()
    # `the_header_matches` writes a fixed `layout.c`/`layout` in CARGO_TARGET_TMPDIR, so serialize full `header` runs.
    capi_header_lock = threading.Lock()

    t_sync = time.monotonic()
    sync_workspace(root, built, schema_dir)

    results = {}
    orig_texts = {}
    schema_items = []
    fallback_bugs = []

    for idx, bug in enumerate(bugs):
        name, file_spec, old, new = bug
        rel = src_rel(file_spec)
        dst = schema_dir / rel
        if rel not in orig_texts:
            orig_texts[rel] = dst.read_text()
        text = orig_texts[rel]
        if old and old not in text:
            results[name] = "OUT OF DATE: text to replace not found"
            print(f"{results[name]:8} {0.0:5.1f} s  {name}", flush=True)
            continue
        mid = idx + 1
        sig = bug_sig(file_spec, old, new)
        crate, sub = file_spec.split("/", 1)
        if sig in incompat:
            fallback_bugs.append(bug)
            continue
        spans = []
        pos = 0
        while True:
            i = text.find(old, pos)
            if i < 0:
                break
            spans.append((i, i + len(old)))
            pos = i + len(old)
        rewritten = (
            schema_rewrite_c(mid, old, new, text, spans)
            if sub.startswith("c/")
            else schema_rewrite_rust(mid, old, new, text, spans)
        )
        if rewritten is None:
            fallback_bugs.append(bug)
            continue
        espans, ereps = rewritten
        schema_items.append(
            {
                "bug": bug,
                "name": name,
                "file": file_spec,
                "rel": rel,
                "crate": crate,
                "old": old,
                "new": new,
                "spans": espans,
                "reps": ereps,
                "mid": mid,
                "sig": sig,
            }
        )

    # Greedy span coloring per file to partition schema_items into conflict-free waves.
    waves = []
    by_rel = collections.defaultdict(list)
    for item in schema_items:
        by_rel[item["rel"]].append(item)
    for rel, items in by_rel.items():
        rel_waves = []
        for item in items:
            placed = False
            for wi, used in enumerate(rel_waves):
                conflict = any(a0 < b1 and b0 < a1 for a0, a1 in item["spans"] for b0, b1 in used)
                if not conflict:
                    used.extend(item["spans"])
                    while len(waves) <= wi:
                        waves.append([])
                    waves[wi].append(item)
                    placed = True
                    break
            if not placed:
                wi = len(rel_waves)
                rel_waves.append(list(item["spans"]))
                while len(waves) <= wi:
                    waves.append([])
                waves[wi].append(item)

    print(
        f"[schemata] {len(schema_items)} schema candidates across {len(waves)} wave(s), "
        f"{len(fallback_bugs)} fallback (sync {time.monotonic() - t_sync:.1f}s)",
        flush=True,
    )

    clean_checked = set()
    ncpu = max(1, os.cpu_count() or 4)
    # Limit simultaneous endless loops so they never starve fast tests.
    endless_sem = threading.Semaphore(max(4, ncpu // 2))

    for wi, wave in enumerate(waves):
        active = list(wave)
        touched_rels = {item["rel"] for item in active}
        while active:
            crates_needed = set()
            want_lib_any = False
            tests_needed = set()
            for item in active:
                cs, wl, ts, _ = test_plan(item["name"], item["file"])
                crates_needed.update(cs)
                want_lib_any = want_lib_any or wl
                tests_needed.update(ts)
            for c_bug in clean:
                c_crate = c_bug[1].split("/", 1)[0]
                if c_crate not in clean_checked and c_crate in {item["crate"] for item in active}:
                    cs, wl, ts, _ = test_plan(c_bug[0], c_bug[1])
                    crates_needed.update(cs)
                    want_lib_any = want_lib_any or wl
                    tests_needed.update(ts)

            line_map = apply_wave_files(schema_dir, orig_texts, active)
            t_build = time.monotonic()
            ok, exes, errors, error_crates = compile_wave(
                schema_dir, environment, crates_needed, want_lib_any, tests_needed
            )
            if ok:
                print(
                    f"[schemata] wave {wi}: compiled {len(active)} mutants in {time.monotonic() - t_build:.1f}s",
                    flush=True,
                )
                break

            # Identify offending mutants from compiler error line spans.
            exact_bad = set()
            near_bad = set()
            for err_file, spans in errors.items():
                p = pathlib.Path(err_file)
                rel = str(p.relative_to(schema_dir)) if p.is_absolute() and schema_dir in p.parents else err_file
                if rel in line_map:
                    for ls, le in spans:
                        hit = False
                        for m_ls, m_le, mid in line_map[rel]:
                            if ls <= m_le and le >= m_ls:
                                exact_bad.add(mid)
                                hit = True
                        if not hit and line_map[rel]:
                            before_m = [x for x in line_map[rel] if x[0] <= ls]
                            nearest = before_m[-1] if before_m else line_map[rel][0]
                            near_bad.add(nearest[2])
            bad_mids = exact_bad or near_bad
            if not bad_mids:
                if error_crates:
                    bad_mids = {it["mid"] for it in active if f"dragoon-{it['crate']}" in error_crates}
                else:
                    bad_mids = {it["mid"] for it in active}

            print(
                f"[schemata] wave {wi}: moving {len(bad_mids)} incompatible mutant(s) to fallback",
                flush=True,
            )
            next_active = []
            for item in active:
                if item["mid"] in bad_mids:
                    fallback_bugs.append(item["bug"])
                    if item["mid"] in exact_bad or len(bad_mids) <= 8:
                        incompat.add(item["sig"])
                else:
                    next_active.append(item)
            restore_files(schema_dir, orig_texts, touched_rels)
            active = next_active

        if not active:
            restore_files(schema_dir, orig_texts, touched_rels)
            continue

        # 1. Run deduplicated clean baselines (`DRAGOON_MUTANT=0`) FIRST on an uncontended CPU.
        wave_crates = {item["crate"] for item in active}
        wave_clean = [
            cb for cb in clean if cb[1].split("/", 1)[0] in wave_crates and cb[1].split("/", 1)[0] not in clean_checked
        ]
        if wave_clean:
            # Deduplicate clean binaries by (pkg, kind, tname): if any clean check runs the whole binary (only == ()),
            # that superset covers filtered runs of the same binary too!
            clean_bin_jobs = {}
            clean_deps = {}
            full_bins = set()
            for cb in wave_clean:
                cname, cfile, _, _ = cb
                targets, only = matching_targets(exes, cname, cfile)
                if not only:
                    for pkg, kind, tname, _ in targets:
                        full_bins.add((pkg, kind, tname))
            for cb in wave_clean:
                cname, cfile, _, _ = cb
                targets, only = matching_targets(exes, cname, cfile)
                keys = []
                for pkg, kind, tname, exe in targets:
                    eff_only = () if (pkg, kind, tname) in full_bins else tuple(only)
                    bkey = (pkg, kind, tname, eff_only)
                    clean_bin_jobs[bkey] = exe
                    keys.append(bkey)
                clean_deps[cname] = keys

            def run_clean_bin(bkey, exe):
                pkg, _, tname, only = bkey
                pkg_dir = schema_dir / "crates" / pkg
                env = environment | {"DRAGOON_MUTANT": "0", "CARGO_MANIFEST_DIR": str(pkg_dir)}
                rc, _ = run_binary(exe, [*only, "--test-threads=12"], pkg_dir, env, timeout=90)
                return bkey, ("endless" if rc is None else "passes" if rc == 0 else "caught")

            t_clean = time.monotonic()
            clean_bin_res = {}
            with concurrent.futures.ThreadPoolExecutor(max_workers=min(len(clean_bin_jobs), max(1, ncpu // 2))) as pool:
                for fut in concurrent.futures.as_completed(
                    [pool.submit(run_clean_bin, bk, ex) for bk, ex in clean_bin_jobs.items()]
                ):
                    bk, st = fut.result()
                    clean_bin_res[bk] = st
            dt_clean = time.monotonic() - t_clean
            for cb in wave_clean:
                cname = cb[0]
                sts = [clean_bin_res[bk] for bk in clean_deps[cname]]
                res = "endless" if "endless" in sts else "caught" if "caught" in sts else "passes"
                results[cname] = res
                print(f"{res:8} {dt_clean:5.1f} s  {cname}", flush=True)
                clean_checked.add(cb[1].split("/", 1)[0])

        # 2. Run mutants in parallel (with killer cache + non-starving endless semaphore).
        def run_one_target(pkg, tname, exe, args, mid, timeout):
            pkg_dir = schema_dir / "crates" / pkg
            env = environment | {"DRAGOON_MUTANT": str(mid), "CARGO_MANIFEST_DIR": str(pkg_dir)}
            # `the_header_matches` already ran in the clean baseline and writes a shared layout.c path;
            # skip it in parallel mutant runs (unless explicitly targeted by --exact) so header tests run in parallel.
            if pkg == "dragoon-capi" and tname == "header" and "--exact" not in args:
                args = [*args, "--skip", "the_header_matches"]
            elif pkg == "dragoon-capi" and tname == "header" and "the_header_matches" in args:
                with capi_header_lock:
                    return run_binary(exe, args, pkg_dir, env, timeout=timeout)
            return run_binary(exe, args, pkg_dir, env, timeout=timeout)

        def run_mutant_one(item):
            t0 = time.monotonic()
            name = item["name"]
            mid = item["mid"]
            targets, only = matching_targets(exes, name, item["file"])
            target_by_key = {(pkg, kind, tname): exe for pkg, kind, tname, exe in targets}

            with cache_lock:
                cached = dict(killers[name]) if name in killers else None

            if cached and cached.get("test"):
                key = (cached["pkg"], cached["kind"], cached["tname"])
                exe = target_by_key.get(key)
                if exe is not None:
                    is_end = bool(cached.get("endless"))
                    tout = 15 if is_end else 45
                    if is_end:
                        with endless_sem:
                            rc, _ = run_one_target(key[0], key[2], exe, ["--exact", cached["test"], "--test-threads=1"], mid, tout)
                    else:
                        rc, _ = run_one_target(key[0], key[2], exe, ["--exact", cached["test"], "--test-threads=1"], mid, tout)
                    if rc is None:
                        return name, "endless", time.monotonic() - t0
                    if rc != 0:
                        return name, "caught", time.monotonic() - t0
                    with cache_lock:
                        killers.pop(name, None)

            ordered = list(targets)
            if cached:
                ckey = (cached["pkg"], cached["kind"], cached["tname"])
                ordered.sort(key=lambda x: 0 if (x[0], x[1], x[2]) == ckey else 1)

            for pkg, kind, tname, exe in ordered:
                is_cached_endless = bool(
                    cached and cached.get("endless") and (cached["pkg"], cached["kind"], cached["tname"]) == (pkg, kind, tname)
                )
                if is_cached_endless:
                    with endless_sem:
                        rc, out = run_one_target(pkg, tname, exe, [*only, "--test-threads=1"], mid, 15)
                else:
                    rc, out = run_one_target(pkg, tname, exe, [*only, "--test-threads=4"], mid, 90)
                if rc is None:
                    m = STARTED_RE.search(out) if is_cached_endless else None
                    fn_name = m.group(1) if m else (cached.get("test") if is_cached_endless else None)
                    with cache_lock:
                        killers[name] = {"pkg": pkg, "kind": kind, "tname": tname, "test": fn_name, "endless": True}
                    return name, "endless", time.monotonic() - t0
                if rc != 0:
                    m = FAILED_RE.search(out)
                    fn_name = m.group(1) if m else None
                    with cache_lock:
                        killers[name] = {"pkg": pkg, "kind": kind, "tname": tname, "test": fn_name, "endless": False}
                    return name, "caught", time.monotonic() - t0

            return name, "MISSED", time.monotonic() - t0

        # Schedule previously-endless first so they overlap cleanly with fast mutants.
        active.sort(key=lambda it: 0 if killers.get(it["name"], {}).get("endless") else 1)
        n_cached = sum(1 for it in active if killers.get(it["name"], {}).get("test"))
        wave_workers = ncpu if n_cached >= len(active) // 2 else max(1, ncpu // 4)

        with concurrent.futures.ThreadPoolExecutor(max_workers=wave_workers) as pool:
            for fut in concurrent.futures.as_completed([pool.submit(run_mutant_one, it) for it in active]):
                rname, rres, dt = fut.result()
                results[rname] = rres
                print(f"{rres:8} {dt:5.1f} s  {rname}", flush=True)

        restore_files(schema_dir, orig_texts, touched_rels)

    # 3. Run remaining clean checks + fallback mutants using persistent per-worker copies + killer cache.
    rem_clean = [cb for cb in clean if cb[1].split("/", 1)[0] not in clean_checked]
    # Schedule previously-endless or non-exact fallbacks first so long tails overlap with fast fallbacks.
    fallback_bugs.sort(
        key=lambda b: (0 if killers.get(b[0], {}).get("endless") else 1 if not killers.get(b[0], {}).get("test") else 2)
    )
    todo_fb = rem_clean + fallback_bugs
    if todo_fb:
        print(f"[schemata] running {len(fallback_bugs)} fallback mutant(s) + {len(rem_clean)} clean check(s)", flush=True)
        q = queue.SimpleQueue()
        for b in todo_fb:
            q.put(b)
        n_workers = min(len(todo_fb), max(1, ncpu // 2))

        def fast_fallback_worker(n):
            copy = work / f"fb_{n}"
            sync_workspace(root, built, copy)
            env_base = environment | {"CARGO_TARGET_DIR": str(copy / "target")}
            while True:
                try:
                    bug = q.get_nowait()
                except queue.Empty:
                    break
                name, file_spec, old, new = bug
                t0 = time.monotonic()
                rel = src_rel(file_spec)
                src = copy / rel
                text = src.read_text()
                if old and old not in text:
                    results[name] = "OUT OF DATE: text to replace not found"
                    print(f"{results[name]:8} {0.0:5.1f} s  {name}", flush=True)
                    continue
                with cache_lock:
                    cached = dict(killers[name]) if (old and name in killers) else None
                res = None
                if cached and cached.get("pkg"):
                    pkg = cached["pkg"]
                    kind = cached["kind"]
                    tname = cached["tname"]
                    fn_name = cached.get("test")
                    short_c = pkg.removeprefix("dragoon-")
                    _, _, _, only = test_plan(name, file_spec)
                    run_args = ["--exact", fn_name, "--test-threads=1"] if fn_name else [*only, "--test-threads=4"]
                    if pkg == "dragoon-capi" and tname == "header" and not fn_name:
                        run_args += ["--skip", "the_header_matches"]
                    tout = 15 if cached.get("endless") else 60
                    try:
                        src.write_text(text.replace(old, new))
                        ok, exes, _, _ = compile_wave(
                            copy, environment, [short_c], kind == "lib", [] if kind == "lib" else [tname], jobs=2
                        )
                        if not ok:
                            res = "DOES NOT COMPILE"
                        else:
                            exe = exes.get((pkg, kind, tname))
                            if exe is not None:
                                pkg_dir = copy / "crates" / pkg
                                env = environment | {"CARGO_MANIFEST_DIR": str(pkg_dir)}
                                rc, _ = run_binary(exe, run_args, pkg_dir, env, timeout=tout)
                                if rc is None:
                                    res = "endless"
                                elif rc != 0:
                                    res = "caught"
                    finally:
                        src.write_text(text)
                    if res is None:
                        with cache_lock:
                            killers.pop(name, None)
                if res is None:
                    if old:
                        crates, want_lib, tests, only = test_plan(name, file_spec)
                        try:
                            src.write_text(text.replace(old, new))
                            ok, exes, _, _ = compile_wave(copy, environment, crates, want_lib, tests, jobs=2)
                            if not ok:
                                res = "DOES NOT COMPILE"
                            else:
                                targets, only = matching_targets(exes, name, file_spec)
                                res = "MISSED"
                                for pkg, kind, tname, exe in targets:
                                    pkg_dir = copy / "crates" / pkg
                                    env = environment | {"CARGO_MANIFEST_DIR": str(pkg_dir)}
                                    rc, out = run_binary(exe, [*only, "--test-threads=4"], pkg_dir, env, timeout=90)
                                    if rc is None:
                                        with cache_lock:
                                            killers[name] = {
                                                "pkg": pkg,
                                                "kind": kind,
                                                "tname": tname,
                                                "test": None,
                                                "endless": True,
                                            }
                                        res = "endless"
                                        break
                                    if rc != 0:
                                        m = FAILED_RE.search(out)
                                        fn_name = m.group(1) if m else None
                                        with cache_lock:
                                            killers[name] = {
                                                "pkg": pkg,
                                                "kind": kind,
                                                "tname": tname,
                                                "test": fn_name,
                                                "endless": False,
                                            }
                                        res = "caught"
                                        break
                        finally:
                            src.write_text(text)
                    else:
                        res = fallback_attempt(copy, bug)
                results[name] = res
                print(f"{res:8} {time.monotonic() - t0:5.1f} s  {name}", flush=True)

        with concurrent.futures.ThreadPoolExecutor(n_workers) as pool:
            for f in [pool.submit(fast_fallback_worker, n) for n in range(n_workers)]:
                f.result()

    if use_cache:
        cache["incompatible"] = sorted(incompat)
        save_cache(cache_path, cache)

    return results
