#!/usr/bin/env python3
"""Fail when a change adds dependencies between modules that depend on each other.

    module_dependencies.py BASE [HEAD]

A module is a file or a directory directly in src/runtime. It depends on another
one if it names it (`super::other`, `crate::runtime::other`) or calls a `Store`
method that only the other one defines. Tests don't count.

Two modules that depend on each other, directly or through others, can't be
understood or changed alone. The number of such dependencies may only fall
(#2103). A dependency on a module outside every cycle is always fine, as long as
it doesn't close a new one.
"""
import collections
import re
import subprocess
import sys

ROOT = "src/runtime/"
NAMED = re.compile(r"(?:\bsuper::|\bcrate::runtime::)(?:super::)*(\w+)")
GROUP = re.compile(r"\buse (?:super|crate::runtime)::\{(.*?)\};", re.S)
TEST_MODULE = re.compile(r"^([ \t]*)#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))? )?mod \w+\s*\{\n", re.M)


def sources(revision):
    """The text of each module at the revision, without comments and tests."""
    def git(*arguments):
        return subprocess.run(["git", *arguments], capture_output=True, text=True, check=True).stdout

    modules = collections.defaultdict(str)
    for path in git("ls-tree", "-r", "--name-only", revision, ROOT).splitlines():
        name = path[len(ROOT):-3]
        if path.endswith(".rs") and "test" not in name.split("/")[-1]:
            modules[name.split("/")[0]] += without_tests(git("show", f"{revision}:{path}"))
    return modules


def without_tests(text):
    text = re.sub(r"//[^\n]*", "", text)
    while found := TEST_MODULE.search(text):
        # The module ends with a brace as far in as its first line.
        end = text.find(f"\n{found[1]}}}\n", found.end() - 1)
        text = text[:found.start()] + (text[end + len(found[1]) + 3:] if end >= 0 else "")
    return text


def dependencies(modules):
    defined = collections.defaultdict(set)
    for name, text in modules.items():
        for function in re.findall(r"\bfn (\w+)", text):
            defined[function].add(name)
    edges = {}
    for name, text in modules.items():
        used = set(NAMED.findall(text))
        for group in GROUP.findall(text):
            while re.search(r"\{[^{}]*\}", group):
                group = re.sub(r"\{[^{}]*\}", "", group)
            used.update(re.findall(r"(?:^|,)\s*(\w+)", group))
        for function in re.findall(r"\bSelf::(\w+)\(", text):
            if len(defined[function]) == 1 and name not in defined[function]:
                used |= defined[function]
        edges[name] = (used & modules.keys()) - {name}
    return edges


def cycles(edges):
    """Maps each module to its strongly connected component (Kosaraju)."""
    order, seen = [], set()
    for start in edges:
        stack = [(start, iter(sorted(edges[start])))] if start not in seen else []
        seen.add(start)
        while stack:
            name, rest = stack[-1]
            following = next((other for other in rest if other not in seen), None)
            if following is None:
                order.append(name)
                stack.pop()
            else:
                seen.add(following)
                stack.append((following, iter(sorted(edges[following]))))
    back = collections.defaultdict(set)
    for name, used in edges.items():
        for other in used:
            back[other].add(name)
    component = {}
    for start in reversed(order):
        stack = [start] if start not in component else []
        while stack:
            name = stack.pop()
            if name not in component:
                component[name] = start
                stack.extend(other for other in back[name] if other not in component)
    return component


def measure(modules):
    edges = dependencies(modules)
    component = cycles(edges)
    circular = {(name, other) for name, used in edges.items() for other in used if component[name] == component[other]}
    largest = max(collections.Counter(component.values()).values(), default=0)
    stores = sum(bool(re.search(r"\bstore_methods!|\bimpl<[^{]*?\bStore<DB>", text)) for text in modules.values())
    return circular, largest, stores


def main():
    base, head = sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else "HEAD"
    before, after = measure(sources(base)), measure(sources(head))
    print(f"Dependencies inside cycles: {len(before[0])} before, {len(after[0])} now")
    print(f"Modules in the largest cycle: {before[1]} before, {after[1]} now")
    print(f"Modules that add methods to Store: {before[2]} before, {after[2]} now")
    for title, changed in (("New", after[0] - before[0]), ("Gone", before[0] - after[0])):
        for name, other in sorted(changed):
            print(f"  {title}: {name} -> {other}")
    if len(after[0]) > len(before[0]):
        print("This change adds dependencies between modules that depend on each other (#2103).\n"
              "Move what both need into a module that uses neither, or remove another dependency from a cycle.")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
