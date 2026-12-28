"""
The answers that XG must give, written down in recorded/<name>.jsonl: one line for each, with what was
asked and the text of the answer. Of a long one it has the length and a hash.

A check that uses it takes --record, which writes the file again. Look at what git says of it then: each
changed line is an answer that a client gets otherwise than before. XG_LAB_ANSWERS=<folder> keeps every
answer as a whole: with the folders of two builds, `diff -r` shows what is behind a changed hash.
"""

import hashlib
import json
import os
import pathlib
import threading

FOLDER = pathlib.Path(__file__).resolve().parent / "recorded"
LONG = 600


class Recorded:
    """What is asked is named "<group>: <what>"; asked again, it gets a number."""

    def __init__(self, name, record=False, long=LONG):
        self.path, self.record, self.long = FOLDER / (name + ".jsonl"), record, long
        self.known, self.asked, self.lock = {}, {}, threading.Lock()
        if self.path.exists():
            self.known = {line[0]: line[1:] for line in map(json.loads, self.path.read_text("utf-8").splitlines())}
        self.whole = os.environ.get("XG_LAB_ANSWERS") and pathlib.Path(os.environ["XG_LAB_ANSWERS"]) / name

    def short(self, text):
        if len(text) <= self.long:
            return [text]
        return [len(text), hashlib.sha256(text.encode("utf-8", "surrogatepass")).hexdigest()[:16]]

    def differs(self, what, answer):
        """None, or what is wrong with this answer."""
        text = answer if isinstance(answer, str) else json.dumps(answer, ensure_ascii=False, sort_keys=True)
        if len(what) > 200:
            what = what[:150] + " " + self.short(what)[-1][:16]
        found = self.short(text)
        with self.lock:
            name, n = what, 1
            while name in self.asked:
                n += 1
                name = "%s #%d" % (what, n)
            self.asked[name] = found
        if self.whole:
            self.whole.mkdir(parents=True, exist_ok=True)
            (self.whole / hashlib.sha256(name.encode("utf-8", "surrogatepass")).hexdigest()[:16]).write_text(name + "\n" + text, "utf-8", "surrogatepass")
        if self.record or found == self.known.get(name):
            return None
        if name not in self.known:
            return "%s: this answer is not recorded: %s" % (name, text[:3000])
        expected = self.known[name]
        return "%s:\n    recorded %s\n    found    %s" % (
            name, expected[0] if len(expected) == 1 else "%d characters, hash %s" % tuple(expected),
            text[:3000] if len(found) == 1 else "%d characters, hash %s: %s" % (*found, text[:3000]))

    def end(self):
        """Writes them, or says which were not asked although others of their group were."""
        group = lambda name: name.split(": ")[0]
        groups = set(map(group, self.asked))
        if self.record:
            lines = {name: line for name, line in self.known.items() if group(name) not in groups} | self.asked
            self.path.write_text("".join(json.dumps([name, *lines[name]], ensure_ascii=False) + "\n" for name in sorted(lines)), "utf-8")
            print("%d answers are in %s" % (len(self.asked), self.path))
        return [name for name in self.known if group(name) in groups and name not in self.asked] if not self.record else []
