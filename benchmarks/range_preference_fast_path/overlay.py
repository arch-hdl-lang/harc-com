"""Specialize two audited generated sites in the pinned benchmark fixture."""

from hashlib import sha256
import re

BODY = re.compile(
    r"auto _harc_rt_generated_solver = \[&\]\(\) -> harc_rt::random::HarcSolveStatus \{"
    r".*?(?=auto _harc_rt_solve_status =)",
    re.S,
)
PREFERENCE = (
    "bool _harc_preferences_rejected = "
    "harc_z3_incremental_preferences(_s, _harc_preferences, _harc_rt_iteration);"
)
REPLACEMENT = """bool _harc_preferences_rejected = false;
                        if (harc_benchmark_range_fast_path) {
                            const unsigned n = _harc_preferences.size();
                            const unsigned start = _harc_rt_iteration % n;
                            for (unsigned offset = 0; offset < n; ++offset)
                                _s.add(_harc_preferences[(start + offset) % n]);
                        } else {
                            _harc_preferences_rejected = harc_z3_incremental_preferences(_s, _harc_preferences, _harc_rt_iteration);
                        }"""
# Hash the audited solver bodies emitted by bdaa3769. Even an extra
# assertion with an unchanged preference count must invalidate the overlay.
SITES = {
    "WideRanges": (
        2,
        "96d591d605bdccbe78495f8053192584e816557ac36607e28ae657dce353a7b9",
    ),
    "ExtremeRanges": (
        3,
        "c7c32a7c98b556214f8afb8f9d0c8a72ec8e534753fcb22846d8d77b2061ca24",
    ),
}


def fingerprint(body, site):
    # Source paths affect emitted identifiers. Normalize the single lease tag
    # and coverage-plan ID without masking any constraints or literal bounds.
    tags = re.findall(r"_solver_site_(\d+|h[0-9a-f]+_b\d+_e\d+)_z3_context", body)
    if len(tags) != 1:
        raise ValueError(f"{site} has an unexpected site tag")
    body = body.replace("_solver_site_" + tags[0], "_solver_site_AUDITED")
    plan = rf'(= \{{"{re.escape(site)}", )\d+ULL,'
    body, count = re.subn(plan, r"\g<1>ID,", body)
    if count != 1:
        raise ValueError(f"{site} has an unexpected coverage plan")
    return sha256(body.strip().encode()).hexdigest()


def specialize(text):
    seen = set()

    def change(match):
        body = match[0]
        sites = [name for name in SITES if f'= {{"{name}",' in body]
        if not sites:
            return body
        if len(sites) != 1 or sites[0] in seen:
            raise ValueError("ambiguous range-only benchmark site")
        site = sites[0]
        count, expected_digest = SITES[site]
        if (
            body.count(PREFERENCE) != 1
            or body.count("_harc_preferences.push_back(") != count
        ):
            raise ValueError(f"{site} preference shape changed")
        if "harc_unique_values(" in body:
            raise ValueError(f"{site} has uniqueness constraints")
        if fingerprint(body, site) != expected_digest:
            raise ValueError(f"{site} generated solver changed since the audit")
        seen.add(site)
        return body.replace(PREFERENCE, REPLACEMENT, 1)

    transformed = BODY.sub(change, text)
    if seen != SITES.keys():
        raise ValueError(f"missing range-only sites: {sorted(SITES.keys() - seen)}")
    return (
        r"""#include <cstdlib>
static const bool harc_benchmark_range_fast_path = [] {
    const char* mode = std::getenv("HARC_EXPERIMENTAL_RANGE_FAST_PATH");
    return mode && mode[0] == '1' && mode[1] == '\0';
}();
"""
        + transformed
    )
