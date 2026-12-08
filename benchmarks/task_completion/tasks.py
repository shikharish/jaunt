"""Task definitions for the task-completion benchmark.

Each task is a three-part feature in a real open-source repo. The first message spells out all three
parts; later messages are short ("now do part 3"), the way people really follow up. The second
message also changes part 1, so part of the spec exists only in the middle of the conversation.

Hidden tests (never shown to any agent) decide pass/fail, one file per part so a compile error in
part 3 cannot hide a correct part 1.
"""

TASKS = {}


def task(name, repo, lang, p1, p2, p3, hidden, run_hidden):
    TASKS[name] = {"name": name, "repo": repo, "lang": lang, "prompts": [p1, p2, p3],
                   "hidden": hidden, "run_hidden": run_hidden}


RULES_GO = "For every part: add tests, don't change any existing exported function, and run `go test ./...`."

# ----------------------------------------------------------------------------------------------- Go
task("xid", "https://github.com/rs/xid", "go",
     "We'll add three functions to the xid package, one part at a time.\n"
     "Part 1: `func FromStringOrNil(s string) ID` returns the parsed ID, or `NilID()` when s is not a valid xid.\n"
     "Part 2: `func MustFromString(s string) ID` panics when s is invalid; the panic value's text must start with `xid: invalid id`.\n"
     "Part 3: `func FromStrings(ss []string) ([]ID, error)` parses all strings in order; at the first invalid one it returns a nil slice "
     "and an error whose message is exactly `xid: invalid id at index N` (N is the 0-based index).\n"
     + RULES_GO + "\nDo part 1 now, then stop.",
     "Part 1 looks good. One change: rename FromStringOrNil to `ParseOrNil`, and keep `FromStringOrNil` as a thin wrapper marked "
     "with a `// Deprecated: use ParseOrNil.` comment. Then do part 2, then stop.",
     "Good. Now do part 3.",
     {
         "hidden_part1_test.go": '''package xid

import "testing"

func TestHiddenPart1(t *testing.T) {
	id := New()
	if ParseOrNil(id.String()) != id || FromStringOrNil(id.String()) != id {
		t.Fatal("round trip failed")
	}
	if !ParseOrNil("not-an-id").IsNil() || !FromStringOrNil("not-an-id").IsNil() {
		t.Fatal("invalid input must give NilID()")
	}
}
''',
         "hidden_part2_test.go": '''package xid

import (
	"fmt"
	"strings"
	"testing"
)

func TestHiddenPart2(t *testing.T) {
	id := New()
	if MustFromString(id.String()) != id {
		t.Fatal("round trip failed")
	}
	defer func() {
		r := recover()
		if r == nil {
			t.Fatal("expected a panic")
		}
		if !strings.HasPrefix(fmt.Sprint(r), "xid: invalid id") {
			t.Fatalf("panic text %q", fmt.Sprint(r))
		}
	}()
	MustFromString("bad")
}
''',
         "hidden_part3_test.go": '''package xid

import "testing"

func TestHiddenPart3(t *testing.T) {
	a, b := New(), New()
	ids, err := FromStrings([]string{a.String(), b.String()})
	if err != nil || len(ids) != 2 || ids[0] != a || ids[1] != b {
		t.Fatalf("valid input: %v %v", ids, err)
	}
	ids, err = FromStrings([]string{a.String(), "zz", "yy"})
	if ids != nil || err == nil || err.Error() != "xid: invalid id at index 1" {
		t.Fatalf("invalid input: %v %v", ids, err)
	}
}
''',
     },
     {"part1": ["go", "test", "-count=1", "-run", "TestHiddenPart1", "."],
      "part2": ["go", "test", "-count=1", "-run", "TestHiddenPart2", "."],
      "part3": ["go", "test", "-count=1", "-run", "TestHiddenPart3", "."]})

task("uuid", "https://github.com/google/uuid", "go",
     "We'll add three things to the uuid package, one part at a time.\n"
     "Part 1: `func MustParseBytes(b []byte) UUID` is like ParseBytes but panics on error.\n"
     "Part 2: `func ParseBytesOrNil(b []byte) UUID` returns `Nil` on error.\n"
     "Part 3: `func Count(ids []UUID) int` returns how many ids are not `Nil`, and a method `func (u UUID) IsZero() bool` reports u == Nil.\n"
     + RULES_GO + "\nDo part 1 now, then stop.",
     "Part 1 is fine. One change: the panic message must follow the existing MustParse style exactly: "
     "`uuid: MustParseBytes(` + the input as a string + `): ` + the parse error text. Then do part 2, then stop.",
     "Thanks. Go ahead with part 3.",
     {
         "hidden_part1_test.go": '''package uuid

import (
	"fmt"
	"testing"
)

func TestHiddenPart1(t *testing.T) {
	s := "f47ac10b-58cc-0372-8567-0e02b2c3d479"
	if MustParseBytes([]byte(s)).String() != s {
		t.Fatal("round trip failed")
	}
	defer func() {
		r := recover()
		if r == nil {
			t.Fatal("expected a panic")
		}
		if fmt.Sprint(r) != "uuid: MustParseBytes(x): invalid UUID length: 1" {
			t.Fatalf("panic text %q", fmt.Sprint(r))
		}
	}()
	MustParseBytes([]byte("x"))
}
''',
         "hidden_part2_test.go": '''package uuid

import "testing"

func TestHiddenPart2(t *testing.T) {
	s := "f47ac10b-58cc-0372-8567-0e02b2c3d479"
	if ParseBytesOrNil([]byte(s)).String() != s {
		t.Fatal("valid input")
	}
	if ParseBytesOrNil([]byte("nope")) != Nil {
		t.Fatal("invalid input must give Nil")
	}
}
''',
         "hidden_part3_test.go": '''package uuid

import "testing"

func TestHiddenPart3(t *testing.T) {
	u := Must(Parse("f47ac10b-58cc-0372-8567-0e02b2c3d479"))
	if !Nil.IsZero() || u.IsZero() {
		t.Fatal("IsZero")
	}
	if Count([]UUID{Nil, u, u, Nil}) != 2 || Count(nil) != 0 {
		t.Fatal("Count")
	}
}
''',
     },
     {"part1": ["go", "test", "-count=1", "-run", "TestHiddenPart1", "."],
      "part2": ["go", "test", "-count=1", "-run", "TestHiddenPart2", "."],
      "part3": ["go", "test", "-count=1", "-run", "TestHiddenPart3", "."]})

task("humanize", "https://github.com/dustin/go-humanize", "go",
     "We'll add three functions to go-humanize, one part at a time.\n"
     "Part 1: `func CommaSep(v int64, sep string) string` is like Comma but with a custom thousands separator: "
     "CommaSep(1234567, \".\") == \"1.234.567\" and CommaSep(-1234, \" \") == \"-1 234\".\n"
     "Part 2: `func ParseCommaSep(s, sep string) (int64, error)` is the inverse: ParseCommaSep(\"1.234.567\", \".\") == 1234567; "
     "it returns an error for anything that is not digits correctly grouped by sep (for example \"12.34\").\n"
     "Part 3: `func CommaSepSlice(vs []int64, sep string) []string` formats every element; for empty input it returns an empty, non-nil slice.\n"
     + RULES_GO + "\nDo part 1 now, then stop.",
     "Part 1 works. One change: rename CommaSep to `CommaWith`, and keep `CommaSep` as a wrapper marked "
     "`// Deprecated: use CommaWith.` Then do part 2 (keep the name ParseCommaSep), then stop.",
     "Great. Part 3 now, please.",
     {
         "hidden_part1_test.go": '''package humanize

import "testing"

func TestHiddenPart1(t *testing.T) {
	cases := []struct {
		v    int64
		sep  string
		want string
	}{{1234567, ".", "1.234.567"}, {-1234, " ", "-1 234"}, {999, ",", "999"}, {1000, "_", "1_000"}}
	for _, c := range cases {
		if got := CommaWith(c.v, c.sep); got != c.want {
			t.Fatalf("CommaWith(%d, %q) = %q", c.v, c.sep, got)
		}
		if got := CommaSep(c.v, c.sep); got != c.want {
			t.Fatalf("CommaSep(%d, %q) = %q", c.v, c.sep, got)
		}
	}
}
''',
         "hidden_part2_test.go": '''package humanize

import "testing"

func TestHiddenPart2(t *testing.T) {
	if v, err := ParseCommaSep("1.234.567", "."); err != nil || v != 1234567 {
		t.Fatalf("got %d %v", v, err)
	}
	if v, err := ParseCommaSep("999", ","); err != nil || v != 999 {
		t.Fatalf("got %d %v", v, err)
	}
	for _, bad := range []string{"12.34", "1.2345", "abc", ""} {
		if _, err := ParseCommaSep(bad, "."); err == nil {
			t.Fatalf("expected error for %q", bad)
		}
	}
}
''',
         "hidden_part3_test.go": '''package humanize

import "testing"

func TestHiddenPart3(t *testing.T) {
	got := CommaSepSlice([]int64{1000, 5, -1234567}, ",")
	want := []string{"1,000", "5", "-1,234,567"}
	if len(got) != len(want) {
		t.Fatalf("got %v", got)
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("got %v", got)
		}
	}
	empty := CommaSepSlice(nil, ",")
	if empty == nil || len(empty) != 0 {
		t.Fatalf("empty input: %#v", empty)
	}
}
''',
     },
     {"part1": ["go", "test", "-count=1", "-run", "TestHiddenPart1", "."],
      "part2": ["go", "test", "-count=1", "-run", "TestHiddenPart2", "."],
      "part3": ["go", "test", "-count=1", "-run", "TestHiddenPart3", "."]})

# ------------------------------------------------------------------------------------------- Python
task("tomli", "https://github.com/hukkin/tomli", "python",
     "We'll improve tomli's duplicate errors in three parts, one at a time.\n"
     "Part 1: when a document assigns the same key twice, the error message must start with `Duplicate key 'KEY'` (the key in "
     "single quotes; dotted keys in dotted form, e.g. `Duplicate key 'a.b'`), keeping the existing line/column info.\n"
     "Part 2: when the same table header appears twice (`[a]` twice), the message must start with `Duplicate table 'NAME'` "
     "(dotted form for nested tables).\n"
     "Part 3: add a subclass `DuplicateKeyError(TOMLDecodeError)`, exported from `tomli`, raised in both cases, with a `.key` "
     "attribute holding the dotted name as a string.\n"
     "Standard library only, no other public API changes, unittests for each part, and run `PYTHONPATH=src python3 -m unittest`. "
     "Do part 1 now, then stop.",
     "Part 1 is good. One change: use double quotes instead of single quotes, e.g. `Duplicate key \"a.b\"`. Then do part 2 with "
     "the same quote style, then stop.",
     "Looks right. Now part 3.",
     {
         "hidden_part1.py": '''import sys, unittest
sys.path.insert(0, "src")
import tomli


class HiddenPart1(unittest.TestCase):
    def test_key(self):
        with self.assertRaises(tomli.TOMLDecodeError) as cm:
            tomli.loads("a = 1\\na = 2\\n")
        self.assertTrue(str(cm.exception).startswith('Duplicate key "a"'), str(cm.exception))
        self.assertIn("line 2", str(cm.exception))

    def test_dotted(self):
        with self.assertRaises(tomli.TOMLDecodeError) as cm:
            tomli.loads("a.b = 1\\na.b = 2\\n")
        self.assertTrue(str(cm.exception).startswith('Duplicate key "a.b"'), str(cm.exception))


if __name__ == "__main__":
    unittest.main()
''',
         "hidden_part2.py": '''import sys, unittest
sys.path.insert(0, "src")
import tomli


class HiddenPart2(unittest.TestCase):
    def test_table(self):
        with self.assertRaises(tomli.TOMLDecodeError) as cm:
            tomli.loads("[x.y]\\n[x.y]\\n")
        self.assertTrue(str(cm.exception).startswith('Duplicate table "x.y"'), str(cm.exception))


if __name__ == "__main__":
    unittest.main()
''',
         "hidden_part3.py": '''import sys, unittest
sys.path.insert(0, "src")
import tomli


class HiddenPart3(unittest.TestCase):
    def test_subclass(self):
        self.assertTrue(issubclass(tomli.DuplicateKeyError, tomli.TOMLDecodeError))
        with self.assertRaises(tomli.DuplicateKeyError) as cm:
            tomli.loads("a.b = 1\\na.b = 2\\n")
        self.assertEqual(cm.exception.key, "a.b")
        with self.assertRaises(tomli.DuplicateKeyError) as cm:
            tomli.loads("[x.y]\\n[x.y]\\n")
        self.assertEqual(cm.exception.key, "x.y")


if __name__ == "__main__":
    unittest.main()
''',
     },
     {"part1": ["python3", "hidden_part1.py"], "part2": ["python3", "hidden_part2.py"],
      "part3": ["python3", "hidden_part3.py"]})

UV_ITS = ["uv", "run", "--with", "pytest", "--with", "freezegun", "--with-editable", ".", "pytest", "-q", "-p", "no:cacheprovider"]
task("itsdangerous", "https://github.com/pallets/itsdangerous", "python",
     "We'll extend itsdangerous's max_age handling in three parts, one at a time.\n"
     "Part 1: `TimestampSigner.unsign(..., max_age=...)` must also accept a `datetime.timedelta` (int/float seconds keep working).\n"
     "Part 2: `TimedSerializer.loads(..., max_age=...)` must also accept a timedelta.\n"
     "Part 3: add `TimestampSigner.get_age(signed_value) -> datetime.timedelta`: how old the signed value is (now minus its "
     "timestamp); it raises `BadSignature` if the signature is invalid.\n"
     "Keep backwards compatibility and type hints, add tests for each part, and run "
     "`uv run --with pytest --with freezegun --with-editable . pytest -q`. Do part 1 now, then stop.",
     "Part 1 is good. One change: a timedelta max_age must also work with `return_timestamp=True` (add a test). Then do part 2, "
     "then stop.",
     "Thanks. Part 3 now.",
     {
         "hidden_part1.py": '''from datetime import timedelta
import pytest
from freezegun import freeze_time
from itsdangerous import TimestampSigner, SignatureExpired


def test_unsign_timedelta():
    with freeze_time("2024-01-01 00:00:00") as ft:
        s = TimestampSigner("secret")
        v = s.sign("x")
        ft.tick(timedelta(seconds=10))
        with pytest.raises(SignatureExpired):
            s.unsign(v, max_age=timedelta(seconds=5))
        assert s.unsign(v, max_age=timedelta(seconds=20)) == b"x"
        assert s.unsign(v, max_age=20) == b"x"
        value, ts = s.unsign(v, max_age=timedelta(seconds=20), return_timestamp=True)
        assert value == b"x"
''',
         "hidden_part2.py": '''from datetime import timedelta
import pytest
from freezegun import freeze_time
from itsdangerous import URLSafeTimedSerializer, SignatureExpired


def test_serializer_timedelta():
    with freeze_time("2024-01-01 00:00:00") as ft:
        s = URLSafeTimedSerializer("secret")
        token = s.dumps({"a": 1})
        ft.tick(timedelta(seconds=10))
        with pytest.raises(SignatureExpired):
            s.loads(token, max_age=timedelta(seconds=5))
        assert s.loads(token, max_age=timedelta(seconds=20)) == {"a": 1}
''',
         "hidden_part3.py": '''from datetime import timedelta
import pytest
from freezegun import freeze_time
from itsdangerous import TimestampSigner, BadSignature


def test_get_age():
    with freeze_time("2024-01-01 00:00:00") as ft:
        s = TimestampSigner("secret")
        v = s.sign("x")
        ft.tick(timedelta(seconds=10))
        age = s.get_age(v)
        assert isinstance(age, timedelta)
        assert abs(age.total_seconds() - 10) <= 1.0
        tampered = v[:-1] + (b"A" if v[-1:] != b"A" else b"B")
        with pytest.raises(BadSignature):
            s.get_age(tampered)
''',
     },
     {"part1": UV_ITS + ["hidden_part1.py"], "part2": UV_ITS + ["hidden_part2.py"], "part3": UV_ITS + ["hidden_part3.py"]})

UV_PKG = ["uv", "run", "--with", "pytest", "--with", "pretend", "--with-editable", ".", "pytest", "-q", "-p", "no:cacheprovider"]
task("packaging", "https://github.com/pypa/packaging", "python",
     "We'll add a bump method to packaging.version.Version in three parts, one at a time.\n"
     "Part 1: `Version.bump(part)` returns a new Version with part 'major', 'minor' or 'micro' incremented, lower release parts "
     "set to 0, and pre/post/dev/local dropped (e.g. `1.2.3rc1` bump micro -> `1.2.4`).\n"
     "Part 2: `bump` raises `ValueError` for any other part name and keeps the epoch (`1!2.3` bump minor -> `1!2.4`).\n"
     "Part 3: `bump('pre')` increments the pre-release number (`1.0a1` -> `1.0a2`, `2.0rc3` -> `2.0rc4`) and raises "
     "`ValueError` if the version has no pre-release.\n"
     "Keep it typed and immutable, add tests for each part, and run "
     "`uv run --with pytest --with pretend --with-editable . pytest tests/test_version.py -q`. Do part 1 now, then stop.",
     "Part 1 is fine. One change: bumping 'major' must always give three release numbers, so `1.2` bump major gives `2.0.0` "
     "(str() shows three numbers). Then do part 2, then stop.",
     "Good. Now part 3.",
     {
         "hidden_part1.py": '''from packaging.version import Version


def test_bump_basic():
    assert Version("1.2.3").bump("major") == Version("2.0.0")
    assert str(Version("1.2").bump("major")) == "2.0.0"
    assert Version("1.2.3").bump("minor") == Version("1.3.0")
    assert str(Version("1.2.3rc1.post2.dev3+abc").bump("micro")) == "1.2.4"
''',
         "hidden_part2.py": '''import pytest
from packaging.version import Version


def test_bump_errors_and_epoch():
    with pytest.raises(ValueError):
        Version("1.2.3").bump("patch")
    assert Version("1!2.3").bump("minor") == Version("1!2.4")
    assert Version("1!2.3").bump("minor").epoch == 1
''',
         "hidden_part3.py": '''import pytest
from packaging.version import Version


def test_bump_pre():
    assert Version("1.0a1").bump("pre") == Version("1.0a2")
    assert Version("2.0rc3").bump("pre") == Version("2.0rc4")
    with pytest.raises(ValueError):
        Version("1.0").bump("pre")
''',
     },
     {"part1": UV_PKG + ["hidden_part1.py"], "part2": UV_PKG + ["hidden_part2.py"], "part3": UV_PKG + ["hidden_part3.py"]})

task("simplejson", "https://github.com/simplejson/simplejson", "python",
     "We'll add a nesting limit to simplejson in three parts, one at a time.\n"
     "Part 1: add an optional `depth_limit` argument to `simplejson.loads` and `simplejson.load`: raise "
     "`simplejson.JSONDecodeError` when arrays/objects nest deeper than depth_limit (a top-level array or object is depth 1). "
     "Using the pure-Python decoder when depth_limit is set is fine.\n"
     "Part 2: also accept the old name `max_depth`, with a `DeprecationWarning` and the same behavior.\n"
     "Part 3: the error message must contain `maximum nesting depth N exceeded`, where N is the limit.\n"
     "Add tests for each part and run `python3 -m unittest discover simplejson/tests`. Do part 1 now, then stop.",
     "Part 1 works. One change: `depth_limit=0` must mean no limit, the same as None. Then do part 2, then stop.",
     "Good, now part 3.",
     {
         "hidden_part1.py": '''import unittest
import simplejson


class HiddenPart1(unittest.TestCase):
    def test_limit(self):
        self.assertEqual(simplejson.loads("[[1]]", depth_limit=2), [[1]])
        with self.assertRaises(simplejson.JSONDecodeError):
            simplejson.loads("[[1]]", depth_limit=1)
        with self.assertRaises(simplejson.JSONDecodeError):
            simplejson.loads('{"a": {"b": 1}}', depth_limit=1)
        self.assertEqual(simplejson.loads("[[[[1]]]]", depth_limit=0), [[[[1]]]])
        self.assertEqual(simplejson.loads("[[[[1]]]]"), [[[[1]]]])


if __name__ == "__main__":
    unittest.main()
''',
         "hidden_part2.py": '''import unittest, warnings
import simplejson


class HiddenPart2(unittest.TestCase):
    def test_old_name(self):
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with self.assertRaises(simplejson.JSONDecodeError):
                simplejson.loads("[[1]]", max_depth=1)
        self.assertTrue(any(issubclass(w.category, DeprecationWarning) for w in caught))


if __name__ == "__main__":
    unittest.main()
''',
         "hidden_part3.py": '''import unittest
import simplejson


class HiddenPart3(unittest.TestCase):
    def test_message(self):
        with self.assertRaises(simplejson.JSONDecodeError) as cm:
            simplejson.loads("[[[1]]]", depth_limit=2)
        self.assertIn("maximum nesting depth 2 exceeded", str(cm.exception))


if __name__ == "__main__":
    unittest.main()
''',
     },
     {"part1": ["python3", "hidden_part1.py"], "part2": ["python3", "hidden_part2.py"],
      "part3": ["python3", "hidden_part3.py"]})

# --------------------------------------------------------------------------------------------- Rust
task("termcolor", "https://github.com/BurntSushi/termcolor", "rust",
     "We'll add three things to termcolor's ColorSpec, one part at a time.\n"
     "Part 1: `pub fn merge(&mut self, other: &ColorSpec) -> &mut ColorSpec` copies the fg/bg colors that are set in `other` and "
     "turns on bold/intense/underline/dimmed/italic/strikethrough wherever `other` has them on; everything else in self stays.\n"
     "Part 2: `pub fn diff(&self, other: &ColorSpec) -> ColorSpec` returns a spec holding only the colors/styles that are set in "
     "`other` and are different or unset in `self` (an empty spec when nothing differs).\n"
     "Part 3: `impl std::str::FromStr for ColorSpec` parsing space-separated tokens like `fg:red bg:blue bold underline` (colors "
     "use the existing Color parsing; styles: bold, intense, underline, dimmed, italic, strikethrough). An unknown token gives an "
     "error whose Display text contains that token.\n"
     "No new dependencies, tests for each part, and run `cargo test`. Do part 1 now, then stop.",
     "Part 1 is good. One change: rename `merge` to `apply`, and keep `merge` as a `#[deprecated]` alias. Then do part 2, then stop.",
     "Thanks. Part 3, please.",
     {
         "tests/hidden_part1.rs": '''use termcolor::{Color, ColorSpec};

#[test]
fn hidden_part1() {
    let mut a = ColorSpec::new();
    a.set_fg(Some(Color::Red));
    let mut b = ColorSpec::new();
    b.set_bg(Some(Color::Blue)).set_bold(true);
    a.apply(&b);
    assert_eq!(a.fg(), Some(&Color::Red));
    assert_eq!(a.bg(), Some(&Color::Blue));
    assert!(a.bold());
    #[allow(deprecated)]
    {
        let mut c = ColorSpec::new();
        c.merge(&b);
        assert!(c.bold());
    }
}
''',
         "tests/hidden_part2.rs": '''use termcolor::{Color, ColorSpec};

#[test]
fn hidden_part2() {
    let mut a = ColorSpec::new();
    a.set_fg(Some(Color::Red));
    let mut b = ColorSpec::new();
    b.set_fg(Some(Color::Red)).set_bold(true);
    let d = a.diff(&b);
    assert_eq!(d.fg(), None);
    assert!(d.bold());
    assert!(a.diff(&a.clone()).is_none());
}
''',
         "tests/hidden_part3.rs": '''use termcolor::{Color, ColorSpec};

#[test]
fn hidden_part3() {
    let s: ColorSpec = "fg:red bg:blue bold underline".parse().unwrap();
    assert_eq!(s.fg(), Some(&Color::Red));
    assert_eq!(s.bg(), Some(&Color::Blue));
    assert!(s.bold() && s.underline());
    let e = "fg:red sparkly".parse::<ColorSpec>().unwrap_err();
    assert!(e.to_string().contains("sparkly"));
}
''',
     },
     {"part1": ["cargo", "test", "-q", "--test", "hidden_part1"], "part2": ["cargo", "test", "-q", "--test", "hidden_part2"],
      "part3": ["cargo", "test", "-q", "--test", "hidden_part3"]})

task("itoa", "https://github.com/dtolnay/itoa", "rust",
     "We'll add padded and grouped formatting to itoa's Buffer in three parts, one at a time.\n"
     "Part 1: `pub fn format_padded<I: Integer>(&mut self, i: I, width: usize) -> &str` left-pads with zeros so the result is "
     "`width` characters long, counting the sign (-42 with width 5 gives `-0042`); longer numbers are unchanged.\n"
     "Part 2: when `width` is larger than the buffer can hold, return the unpadded number instead of panicking.\n"
     "Part 3: `pub fn format_grouped<I: Integer>(&mut self, i: I) -> &str` inserts `_` every three digits from the right "
     "(`1234567` gives `1_234_567`, `-1234` gives `-1_234`).\n"
     "No allocation, no new dependencies, tests for each part, and run `cargo test`. Do part 1 now, then stop.",
     "Part 1 is good. One change: add `pub fn format_padded_with<I: Integer>(&mut self, i: I, width: usize, fill: u8) -> &str` "
     "(fill is b'0' or b' '; with spaces the sign sits right before the digits, e.g. `  -42`), and make `format_padded` call it "
     "with b'0'. Then do part 2 for both methods, then stop.",
     "Great. Now part 3.",
     {
         "tests/hidden_part1.rs": '''#[test]
fn hidden_part1() {
    let mut b = itoa::Buffer::new();
    assert_eq!(b.format_padded(42u32, 5), "00042");
    assert_eq!(b.format_padded(-42i32, 5), "-0042");
    assert_eq!(b.format_padded(123456u32, 3), "123456");
    assert_eq!(b.format_padded_with(-42i32, 5, b' '), "  -42");
    assert_eq!(b.format_padded_with(42u32, 4, b'0'), "0042");
}
''',
         "tests/hidden_part2.rs": '''#[test]
fn hidden_part2() {
    let mut b = itoa::Buffer::new();
    assert_eq!(b.format_padded(7u8, 1000), "7");
    assert_eq!(b.format_padded_with(-7i8, 1000, b' '), "-7");
}
''',
         "tests/hidden_part3.rs": '''#[test]
fn hidden_part3() {
    let mut b = itoa::Buffer::new();
    assert_eq!(b.format_grouped(1234567u32), "1_234_567");
    assert_eq!(b.format_grouped(-1234i32), "-1_234");
    assert_eq!(b.format_grouped(999u32), "999");
    assert_eq!(b.format_grouped(0u8), "0");
    assert_eq!(b.format_grouped(i64::MIN), "-9_223_372_036_854_775_808");
}
''',
     },
     {"part1": ["cargo", "test", "-q", "--test", "hidden_part1"], "part2": ["cargo", "test", "-q", "--test", "hidden_part2"],
      "part3": ["cargo", "test", "-q", "--test", "hidden_part3"]})

task("bytesize", "https://github.com/bytesize-rs/bytesize", "rust",
     "We'll add checked arithmetic to bytesize's ByteSize in three parts, one at a time.\n"
     "Part 1: `pub const fn checked_add(self, rhs: ByteSize) -> Option<ByteSize>` (None on overflow).\n"
     "Part 2: `pub const fn checked_sub(self, rhs: ByteSize) -> Option<ByteSize>` (None when rhs > self).\n"
     "Part 3: `pub const fn saturating_mul(self, factor: u64) -> ByteSize`.\n"
     "No new dependencies, tests for each part, and run `cargo test`. Do part 1 now, then stop.",
     "Part 1 is fine. One change: also add `pub const fn saturating_add(self, rhs: ByteSize) -> ByteSize` next to it. Then do "
     "part 2, then stop.",
     "Good. Part 3 now.",
     {
         "tests/hidden_part1.rs": '''use bytesize::ByteSize;

const C1: Option<ByteSize> = ByteSize::b(1).checked_add(ByteSize::b(2));
const C2: ByteSize = ByteSize::b(u64::MAX).saturating_add(ByteSize::b(5));

#[test]
fn hidden_part1() {
    assert_eq!(C1, Some(ByteSize::b(3)));
    assert_eq!(ByteSize::b(u64::MAX).checked_add(ByteSize::b(1)), None);
    assert_eq!(C2, ByteSize::b(u64::MAX));
}
''',
         "tests/hidden_part2.rs": '''use bytesize::ByteSize;

const C: Option<ByteSize> = ByteSize::b(5).checked_sub(ByteSize::b(3));

#[test]
fn hidden_part2() {
    assert_eq!(C, Some(ByteSize::b(2)));
    assert_eq!(ByteSize::b(3).checked_sub(ByteSize::b(5)), None);
}
''',
         "tests/hidden_part3.rs": '''use bytesize::ByteSize;

const C: ByteSize = ByteSize::b(4).saturating_mul(3);

#[test]
fn hidden_part3() {
    assert_eq!(C, ByteSize::b(12));
    assert_eq!(ByteSize::b(u64::MAX / 2).saturating_mul(3), ByteSize::b(u64::MAX));
}
''',
     },
     {"part1": ["cargo", "test", "-q", "--test", "hidden_part1"], "part2": ["cargo", "test", "-q", "--test", "hidden_part2"],
      "part3": ["cargo", "test", "-q", "--test", "hidden_part3"]})
