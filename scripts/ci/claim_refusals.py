#!/usr/bin/env python3
"""Fail when a poll or a refused completion can answer a reason that no list knows.

    claim_refusals.py [--list]

Once a poll has chosen a task, an error can be the task's own fault, and then
the task is set aside, or anybody else's. claim_faults.rs lists the reasons of
both sides (Server #2210). This walks from the hand-out of tasks, queries and
update validations through every function of src/runtime that they call, collects
the reasons of the refusals there, and compares them with the two lists.

A call is followed if it names a function of the same module, of another module
(`super::other::f`), a method of the same type or of `Store`, or a method of
the transaction. A method on any other value isn't followed. A debug build
stops at a reason on neither list, so the test suites find what is missed here.

The same walk goes through everything that a completion can answer with a 422.
refused_commands.rs lists which of these reasons no repeat can change, so that
the run is blocked, and which can (.github#989).
"""
import collections
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2] / "src/runtime"
STARTS = ["claim_next", "claim_update_validation_in", "claim_query_in", "project_run_summary", "order_waits", "write_local_activities"]
COMPLETIONS = ["complete_or_checkpoint", "complete_or_checkpoint_in", "checked", "check_completion_fields"]
CHOSEN = "tx.handing_out = Some"
# It lets no refusal out: the worker gets it with its own delivery (Server #2300).
KEEPS_REFUSALS = "deliver_where_they_wait"
UNPROCESSABLE = "UNPROCESSABLE_ENTITY"
REFUSE_422 = re.compile(r'refuse\(\s*(?:[a-z_]+::)*StatusCode::UNPROCESSABLE_ENTITY,\s*(?:"([a-z_0-9]+)"|(?:\w+::)*([A-Z][A-Z_]+))')
LITERAL = r'b?r(?P<hashes>#*)".*?"(?P=hashes)|b?"(?:\\.|[^"\\])*"|b?\'(?:\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.)|[^\'\\])\''
COMMENT = re.compile(rf"(?P<kept>{LITERAL})|//[^\n]*|/\*.*?\*/", re.S)
TOKEN = re.compile(rf"{LITERAL}|[{{}}();]", re.S)
TESTS = re.compile(r"#\[cfg\((?:all\()?test[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))? )?mod \w+\s*\{")
CALL = re.compile(r"(?:(\bself|\bSelf|\btx|\bStore::<DB>)\s*(?:\.|::)|((?:\w+::)+))?(\w+)(?:::<[^>]*>)?\s*\(")
REFUSE = re.compile(r'refuse\(\s*(?:[a-z_]+::)*StatusCode::\w+,\s*(?:"([a-z_0-9]+)"|(?:\w+::)*(\w+))')
REFUSED = re.compile(r'Refused\s*\{[^}]*?reason:\s*"([a-z_0-9]+)"[^}]*\}(?!\s*(?:=>|\)|\|))')
ANSWER = re.compile(r'"reason"\s*:\s*(?:"([a-z_0-9]+)"|(?:\w+::)*([A-Z][A-Z_]+))')


def item(text, start):
    """The function or module from `start` to its closing brace."""
    depth, parentheses, opened = 0, 0, False
    for token in TOKEN.finditer(text, start):
        sign = token.group(0)
        if sign == "(" and not opened:
            parentheses += 1
        elif sign == ")" and not opened:
            parentheses -= 1
        elif sign == ";" and not opened and not parentheses:
            return None
        elif sign == "{":
            depth, opened = depth + 1, True
        elif sign == "}":
            depth -= 1
            if opened and not depth:
                return text[start:token.end()]
    return None


def arguments(text):
    """The arguments up to the closing parenthesis, split at the commas."""
    found, depth = [""], 0
    for sign in text:
        if sign in "([{<":
            depth += 1
        elif sign in ")]}>":
            if not depth:
                break
            depth -= 1
        if sign == "," and not depth:
            found.append("")
        else:
            found[-1] += sign
    return [argument.strip() for argument in found]


class Runtime:
    def __init__(self, root, only_422=False):
        self.only_422 = only_422
        self.functions, self.constants = collections.defaultdict(list), {}
        for path in sorted(root.rglob("*.rs")):
            module = path.relative_to(root).as_posix().removesuffix(".rs")
            if module.endswith(("tests", "_bench")):
                continue
            text = COMMENT.sub(lambda found: found.group("kept") or "", path.read_text())
            while tests := TESTS.search(text):
                text = text[:tests.start()] + text[tests.start() + len(item(text, tests.start()) or " "):]
            for name, value in re.findall(r'const (\w+): &(?:\'static )?str = "([a-z_0-9]+)"', text):
                self.constants[name] = value
            for function in re.finditer(r"\bfn (\w+)", text):
                if body := item(text, function.start()):
                    self.functions[function.group(1)].append((module, body))
        # A function that refuses with a reason it is given, and which argument it is.
        self.helpers = {}
        for name, bodies in self.functions.items():
            for module, body in bodies:
                parameters = [parameter.removeprefix("mut ").split(":")[0].strip() for parameter in arguments(body[body.index("(") + 1:])]
                parameters = [parameter for parameter in parameters if parameter not in ("", "self", "&self")]
                for reason in re.findall(r"refuse\(\s*(?:[a-z_]+::)*(?:StatusCode::)?\w+,\s*(\w+)\s*,?\s*\)", body):
                    if reason in parameters and name != "refuse":
                        self.helpers[module, name] = parameters.index(reason)

        self.helpers_422 = self.find_helpers_422() if only_422 else {}

    def find_helpers_422(self):
        """Functions that answer a 422 with a reason they are given: which
        argument it is, and which one is the status, if the caller gives that."""
        texts, found = [], {}
        for name, bodies in self.functions.items():
            for module, body in bodies:
                given = [parameter for parameter in arguments(body[body.index("(") + 1:]) if parameter not in ("", "self", "&self", "mut self")]
                names = [parameter.removeprefix("mut ").split(":")[0].strip() for parameter in given]
                kinds = [parameter.split(":", 1)[-1].strip() for parameter in given]
                status = next((place for place, kind in enumerate(kinds) if kind == "StatusCode"), None)
                for place, kind in enumerate(kinds):
                    if kind == "&'static str" and name != "refuse":
                        texts.append((module, name, names[place], place, status, body[body.index("{"):]))
        for module, name, reason, place, status, body in texts:
            if status is not None or UNPROCESSABLE in body and re.search(rf'"reason"\s*:\s*{reason}\b|UNPROCESSABLE_ENTITY,\s*{reason}\b', body):
                found[module, name] = (place, status)
        # And those that hand the reason on to one of them.
        while True:
            more = {(module, name): (place, status) for module, name, reason, place, status, body in texts if (module, name) not in found
                and any(place_there < len(values) and values[place_there] == reason for (place_there, _), values in self.calls_422(module, body, found))}
            if not more:
                return found
            found.update(more)

    @staticmethod
    def calls_422(module, body, helpers):
        for (home, name), places in helpers.items():
            for call in re.finditer((r"\b" if home == module else rf"\b{home}::") + name + r"\(", body):
                yield places, arguments(body[call.end():call.end() + 400])

    def called(self, module, body):
        for receiver, path, name in set(CALL.findall(body[body.index("{"):])):
            known = self.functions.get(name, [])
            here = [found for found in known if found[0] == module]
            names = [part for part in path.split("::") if part and part not in ("super", "crate", "runtime", "self")]
            if receiver == "tx":
                found = [found for found in known if found[0] == "transaction"]
            elif receiver or names[-1:] in (["Self"], ["Store"]):
                found = here or known
            elif names[-1:] == ["DB"]:
                found = [found for found in known if found[0] in ("backend", "mysql", "postgres")]
            elif names and names[-1][0].isupper():
                found = [found for found in known if found[0] == (names[-2] if len(names) > 1 else module)]
            elif names:
                found = [found for found in known if found[0].split("/")[-1] == names[-1]]
            elif path:
                found = here or known
            else:
                found = here
            for target, text in found:
                yield name, target, text

    def unprocessable(self, module, body):
        """The reasons that `body` answers with a 422, as far as the status stands beside them."""
        for literal, constant in REFUSE_422.findall(body):
            if reason := literal or self.constants.get(constant):
                yield reason
        for status in re.finditer(UNPROCESSABLE, body):
            for literal, constant in ANSWER.findall(body[max(0, status.start() - 250):status.end() + 250]):
                if reason := literal or self.constants.get(constant):
                    yield reason
        for (place, status), given in self.calls_422(module, body, self.helpers_422):
            if place >= len(given) or status is not None and not (status < len(given) and UNPROCESSABLE in given[status]):
                continue
            if literal := re.fullmatch(r'"([a-z_0-9]+)"', given[place]):
                yield literal.group(1)
            elif reason := self.constants.get(given[place].split("::")[-1]):
                yield reason

    def reasons(self, module, body):
        if self.only_422:
            yield from self.unprocessable(module, body)
            return
        for literal, constant in REFUSE.findall(body) + (ANSWER.findall(body) if "Protocol {" in body else []):
            if reason := literal or self.constants.get(constant):
                yield reason
        yield from REFUSED.findall(body)
        for (home, name), position in self.helpers.items():
            for call in re.finditer((r"\b" if home == module else rf"\b{home}::") + name + r"\(", body):
                given = arguments(body[call.end():call.end() + 400])
                if position < len(given):
                    literal = re.search(r'"([a-z_0-9]+)"', given[position])
                    if reason := literal.group(1) if literal else self.constants.get(given[position].split("::")[-1]):
                        yield reason

    def walk(self, starts):
        """Each reason with the first path to it, and how many functions were read."""
        waiting, seen, found = collections.deque(), set(), {}
        for start in starts:
            for module, body in self.functions[start]:
                chosen = body.find(CHOSEN)
                waiting.append((module, "{" + body[chosen:] if chosen > 0 else body, [start]))
        while waiting:
            module, body, path = waiting.popleft()
            for reason in self.reasons(module, body):
                found.setdefault(reason, " > ".join(path[-4:]))
            for name, target, text in self.called(module, body):
                if name != KEEPS_REFUSALS and (name, target, text) not in seen:
                    seen.add((name, target, text))
                    waiting.append((target, text, [*path, f"{target}::{name}"]))
        return found, len(seen)


def listed(source, name):
    block = re.search(rf"const {name}: &\[&str\] = &\[(.*?)\];", source, re.S)
    return re.findall(r'"([a-z_0-9]+)"', block.group(1)) if block else []


def problems(root, starts, lists=("claim_faults.rs", "OWN", "OTHERS"), only_422=False):
    runtime = Runtime(root, only_422)
    found, functions = runtime.walk(starts)
    file, first, second = lists
    source = (root / file).read_text()
    own, others = listed(source, first), listed(source, second)
    constants = [runtime.constants.get(name) for name in re.findall(r"\b[A-Z][A-Z_]+\b", re.search(rf"const {first}: .*?\];", source, re.S).group(0))]
    own += [reason for reason in constants if reason]
    answer = [f"{reason} is on both lists." for reason in sorted(set(own) & set(others))]
    answer += [f"{reason} is on neither list: {path}" for reason, path in sorted(found.items()) if reason not in own and reason not in others]
    return answer, found, functions


def main():
    answer, found, functions = problems(ROOT, STARTS)
    if "--list" in sys.argv:
        for reason, path in sorted(found.items()):
            print(f"{reason}: {path}")
    # So that a change of the code's form can't quietly end the walk.
    if functions < 400 or len(found) < 40:
        sys.exit(f"Only {functions} functions and {len(found)} reasons found. The walk no longer fits the code.")
    if answer:
        sys.exit("\n".join([*answer, "Say in claim_faults.rs whose fault it is. In doubt it isn't the task's."]))
    print(f"{len(found)} reasons in {functions} functions, all known to claim_faults.rs.")
    answer, found, functions = problems(ROOT, COMPLETIONS, ("refused_commands.rs", "VALUES", "OTHERS"), True)
    if functions < 800 or len(found) < 30:
        sys.exit(f"Only {functions} functions and {len(found)} reasons of a refused completion found. The walk no longer fits the code.")
    if answer:
        sys.exit("\n".join([*answer, "Say in refused_commands.rs whether a repeat can make it valid. In doubt it can."]))
    print(f"{len(found)} reasons of a refused completion in {functions} functions, all known to refused_commands.rs.")


if __name__ == "__main__":
    main()
