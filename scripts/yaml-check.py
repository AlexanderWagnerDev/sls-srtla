#!/usr/bin/env python3
"""Validate every workflow and YAML file in the repository.

A broken workflow file is invisible until it is pushed: GitHub shows a red X with a
syntax error at the top, and everything downstream waits. This checks structure,
required keys, and that every referenced script exists.

It uses only the standard library plus PyYAML, and reports clearly when PyYAML is
missing instead of failing obscurely.
"""
import os
import re
import sys

try:
    import yaml
except ImportError:
    print("yaml-check: PyYAML is not installed; install it with 'pip install pyyaml'")
    sys.exit(2)

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
fail = 0


class UniqueKeySafeLoader(yaml.SafeLoader):
    """Reject duplicate keys using GitHub Actions-compatible YAML booleans."""


# PyYAML's YAML 1.1 resolver treats ON and YES as the same boolean key.
# GitHub Actions uses YAML 1.2-style booleans, leaving those keys distinct.
UniqueKeySafeLoader.yaml_implicit_resolvers = {
    key: [(tag, pattern) for tag, pattern in entries if tag != "tag:yaml.org,2002:bool"]
    for key, entries in yaml.SafeLoader.yaml_implicit_resolvers.items()
}
UniqueKeySafeLoader.add_implicit_resolver(
    "tag:yaml.org,2002:bool", re.compile(r"^(?:true|false)$", re.IGNORECASE),
    list("tTfF"),
)


def _construct_unique_mapping(loader, node, deep=False):
    loader.flatten_mapping(node)
    mapping = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        try:
            duplicate = key in mapping
        except TypeError as e:
            raise yaml.constructor.ConstructorError(
                "while constructing a mapping", node.start_mark, "found unhashable key",
                key_node.start_mark,
            ) from e
        if duplicate:
            raise yaml.constructor.ConstructorError(
                "while constructing a mapping", node.start_mark,
                f"found duplicate key {key!r}", key_node.start_mark,
            )
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


UniqueKeySafeLoader.add_constructor(
    yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _construct_unique_mapping
)


def self_test():
    bad = "version: 1\nversion: 2\nupdates: []\n"
    try:
        yaml.load(bad, Loader=UniqueKeySafeLoader)
    except yaml.YAMLError:
        pass
    else:
        raise AssertionError("a duplicate YAML key was accepted")
    assert yaml.load("a: 1\nb: 2\n", Loader=UniqueKeySafeLoader) == {"a": 1, "b": 2}
    assert yaml.load("env: {ON: alpha, YES: beta}\\n".replace("\\n", "\n"), Loader=UniqueKeySafeLoader) == {
        "env": {"ON": "alpha", "YES": "beta"}
    }
    assert yaml.load("enabled: true\\n".replace("\\n", "\n"), Loader=UniqueKeySafeLoader) == {"enabled": True}
    print("yaml-check: self-test passed")


if "--self-test" in sys.argv:
    self_test()
    sys.exit(0)


def fail_with(path, message):
    global fail
    print(f"FAIL {path}: {message}")
    fail += 1


def check_workflow(path):
    with open(path, encoding="utf-8") as f:
        try:
            doc = yaml.load(f, Loader=UniqueKeySafeLoader)
        except yaml.YAMLError as e:
            fail_with(path, f"invalid YAML: {e}")
            return
    if not isinstance(doc, dict):
        fail_with(path, "not a mapping")
        return
    # `on` is parsed as True by YAML 1.1 in some parsers; PyYAML keeps it as a
    # string when quoted, which is why the keys are checked normally.
    if "on" not in doc and True not in doc:
        fail_with(path, "missing the 'on' trigger")
    if "jobs" not in doc:
        fail_with(path, "missing 'jobs'")
        return
    jobs = doc["jobs"]
    if not isinstance(jobs, dict) or not jobs:
        fail_with(path, "'jobs' is empty")
        return
    for name, job in jobs.items():
        if not isinstance(job, dict):
            fail_with(path, f"job '{name}' is not a mapping")
            continue
        # A job that calls a reusable workflow has `uses` instead of
        # `runs-on` and `steps`. Only local workflows are allowed there, and
        # the file must exist.
        if "uses" in job:
            ref = str(job["uses"])
            if not ref.startswith("./.github/workflows/"):
                fail_with(path, f"job '{name}' calls '{ref}': only local reusable workflows are allowed")
            elif not os.path.exists(os.path.join(root, ref[2:])):
                fail_with(path, f"job '{name}' calls '{ref}', which does not exist")
            if "steps" in job or "runs-on" in job:
                fail_with(path, f"job '{name}' has 'uses' together with 'steps' or 'runs-on'")
            continue
        if "runs-on" not in job:
            fail_with(path, f"job '{name}' has no 'runs-on'")
        steps = job.get("steps")
        if steps is not None and not isinstance(steps, list):
            fail_with(path, f"job '{name}' steps is not a list")
            continue
        for step in steps or []:
            if not isinstance(step, dict):
                fail_with(path, f"job '{name}' has a non-mapping step")
                continue
            if "uses" not in step and "run" not in step:
                fail_with(path, f"job '{name}' has a step with neither 'uses' nor 'run'")
            # Every action must be pinned to a commit: a tag can move.
            if "uses" in step:
                ref = str(step["uses"])
                if "@" not in ref:
                    fail_with(path, f"action '{ref}' has no ref")
                else:
                    pin = ref.split("@", 1)[1]
                    if len(pin) != 40 or any(c not in "0123456789abcdef" for c in pin):
                        fail_with(path, f"action '{ref}' is not pinned to a 40-hex commit")
            # Locally referenced scripts must exist.
            if "run" in step:
                run = str(step["run"])
                for token in re.findall(r"[^\s'\"();|&]+", run):
                    token = token.rstrip(".,:;")
                    if "scripts/" not in token:
                        continue
                    rel = token[token.index("scripts/"):]
                    if rel.endswith((".sh", ".py", ".js")):
                        candidate = os.path.join(root, rel)
                        if not os.path.exists(candidate):
                            fail_with(path, f"script '{rel}' does not exist")
    print(f"ok   {os.path.relpath(path, root)}")


workflows = os.path.join(root, ".github", "workflows")
if os.path.isdir(workflows):
    for name in sorted(os.listdir(workflows)):
        if name.endswith((".yml", ".yaml")):
            check_workflow(os.path.join(workflows, name))

dependabot = os.path.join(root, ".github", "dependabot.yml")
if os.path.exists(dependabot):
    with open(dependabot, encoding="utf-8") as f:
        try:
            doc = yaml.load(f, Loader=UniqueKeySafeLoader)
        except yaml.YAMLError as e:
            fail_with(dependabot, f"invalid YAML: {e}")
        else:
            if (
                not isinstance(doc, dict)
                or doc.get("version") != 2
                or not isinstance(doc.get("updates"), list)
                or not doc["updates"]
            ):
                fail_with(dependabot, "must have version: 2 and a non-empty updates list")
            else:
                print(f"ok   {os.path.relpath(dependabot, root)}")

for extra in ["deny.toml", "REUSE.toml"]:
    pass  # TOML, not YAML; covered by cargo-deny and reuse lint.

if fail:
    print(f"yaml-check: {fail} problem(s)")
    sys.exit(1)
print("yaml-check: every file is valid")
