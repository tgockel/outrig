//! `outrig.schema`, and the package outside a kernel, run as a program on the
//! host runs it: the payload's interpreter, with OutRig's package directory on
//! `sys.path` after the standard library and no kernel anywhere.
//!
//! The maintainer's `ReviewResult` and its example completion are copied from
//! `typed-agents.md` unchanged, as `review_fixture.py` and
//! `review_fixture.json`: the decoder has to take them as written.

use std::process::Command;

use super::testing::{package, py, python};

const REVIEW: &str = include_str!("review_fixture.py");
const EXAMPLE: &str = include_str!("review_fixture.json");

/// What every program here starts with: `outrig.schema` imported, the
/// maintainer's classes declared as `review`, their example as `EXAMPLE`,
/// `example()` a fresh copy of it, and `problems(value, schema)` the problems
/// a decode finds, joined, or `decoded`.
const PRELUDE: &str = r#"
import copy, dataclasses, json, os, sys, types, typing
from dataclasses import dataclass
from typing import Annotated, Literal, Optional
sys.path.append(sys.argv[1])
sys.path.append(sys.argv[2])
import outrig
from outrig import schema
from outrig.schema import DecodeError, alias, declare, doc
import review_fixture as rf
from review_fixture import Note, Question, ReviewResult, Verdict
review = declare(ReviewResult)
with open(os.path.join(sys.argv[2], 'review_fixture.json')) as f:
    EXAMPLE = json.load(f)

def example():
    return copy.deepcopy(EXAMPLE)

def problems(value, against=review):
    try:
        against.decode(value)
    except DecodeError as e:
        return '; '.join(map(str, e.problems))
    return 'decoded'

def module(name, source):
    """A module made from `source` and registered, as one imported from a file is."""
    made = sys.modules[name] = types.ModuleType(name)
    exec(source, made.__dict__)
    return made
"#;

/// Run `body`, after [`PRELUDE`], in the payload's interpreter on the host,
/// and return what it printed. A program that fails fails the test.
fn run(body: &str) -> String {
    let fixtures = tempfile::tempdir().expect("tempdir");
    std::fs::write(fixtures.path().join("review_fixture.py"), REVIEW).expect("write");
    std::fs::write(fixtures.path().join("review_fixture.json"), EXAMPLE).expect("write");
    let program = format!("{PRELUDE}\n{}", py(body));
    let output = Command::new(python())
        .args(["-I", "-c", &program])
        .arg(package())
        .arg(fixtures.path())
        .output()
        .expect("the payload's python runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{}\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// On the host, `outrig.schema` imports and works, and what only a kernel has
/// says so rather than being missing: an `AttributeError` would read as a
/// typo, and `hasattr` would hide it.
#[test]
fn outrig_schema_imports_on_the_host_and_runtime_says_it_is_a_kernels() {
    let out = run(r#"
        print(declare(int))
        for name in ('runtime', 'bindings'):
            try:
                getattr(outrig, name)
            except Exception as e:
                print(type(e).__name__, e)
        try:
            from outrig import runtime
        except Exception as e:
            print('from-import', type(e).__name__)
        print(hasattr(outrig, 'config'))
        print([name for name in ('Session', 'Mount', 'Event', 'Missed', 'ShutdownReport',
                                 'ShutdownException', 'current_session') if hasattr(outrig, name)])
        "#);
    assert_eq!(
        out,
        "<schema of int>\n\
         RuntimeError outrig.runtime exists only in an agent's kernel, where OutRig runs agent \
         code, and this Python is not one\n\
         RuntimeError outrig.bindings exists only in an agent's kernel, where OutRig runs agent \
         code, and this Python is not one\n\
         from-import RuntimeError\n\
         False\n\
         []\n"
    );
}

/// The maintainer's classes declare as written, and the example decodes to
/// the instance it describes -- and encodes back to the same JSON.
#[test]
fn the_maintainers_review_result_decodes_its_example() {
    let out = run(r#"
        result = review.decode(example())
        expected = ReviewResult(
            verdict=Verdict(
                status='reject-changes',
                message='The retry loop can spin forever on a permanent error.',
            ),
            notes={'unbounded-retry-loop': Note(
                location='src/net/retry.py:42-42', severity='high',
                message='retry() never gives up on a permanent 4xx, so callers hang.',
                duplicate_status='not-found', duplicate_reference=None,
            )},
            pre_existing_issues={'missing-client-timeout': Note(
                location='src/net/client.py:10-10', severity='medium',
                message='The HTTP client has no default timeout. Base behavior is unchanged by '
                        'this change.',
                duplicate_status='duplicate', duplicate_reference='#123',
            )},
            questions={'intended-retry-budget': Question(
                location=None,
                message='Is there a product requirement for the total retry time?',
            )},
        )
        print(result == expected, type(result.verdict) is Verdict,
              type(result.questions['intended-retry-budget']) is Question)
        print(review.encode(result) == EXAMPLE)
        "#);
    assert_eq!(out, "True True True\nTrue\n");
}

/// The schema text carries every `doc()` text verbatim, each as its field's
/// description, with the shape `typed-agents.md` gives: `Literal` an `enum`,
/// a map an object whose `additionalProperties` is its value's schema, and a
/// dataclass a closed object requiring every field without a default.
#[test]
fn the_review_schema_text_carries_every_doc_verbatim() {
    let out = run(r#"
        text = review.text()
        rendered = json.loads(text)
        docs = []
        for cls in (Verdict, Note, Question, ReviewResult):
            for hint in typing.get_type_hints(cls, include_extras=True).values():
                docs += [m.text for m in hint.__metadata__ if isinstance(m, type(doc('')))]
        print(len(docs), all(text_ in text for text_ in docs))
        defs = rendered['$defs']
        described = [p['description'] for p in rendered['properties'].values()]
        described += [p['description'] for c in defs.values() for p in c['properties'].values()]
        print(sorted(described) == sorted(docs))
        print(rendered['required'], rendered['additionalProperties'], sorted(defs))
        print(list(rendered['properties']))
        print(defs['Note']['required'], defs['Note']['additionalProperties'])
        print(defs['Note']['properties']['severity']['enum'])
        print(rendered['properties']['notes']['additionalProperties'])
        print(defs['Note']['properties']['duplicate-reference']['anyOf'])
        print(defs['Question']['required'])
        "#);
    assert_eq!(
        out,
        "13 True\n\
         True\n\
         ['verdict', 'notes', 'pre-existing-issues'] False ['Note', 'Question', 'Verdict']\n\
         ['verdict', 'notes', 'pre-existing-issues', 'questions']\n\
         ['location', 'severity', 'message', 'duplicate-status', 'duplicate-reference'] False\n\
         ['blocker', 'high', 'medium', 'low']\n\
         {'$ref': '#/$defs/Note'}\n\
         [{'type': 'string'}, {'type': 'null'}]\n\
         ['location', 'message']\n"
    );
}

/// Every `Literal` value decodes as itself and encodes back, the hyphenated
/// ones included.
#[test]
fn every_literal_value_round_trips() {
    let out = run(r#"
        def set_status(v, s): v['verdict']['status'] = s
        def set_severity(v, s): v['notes']['unbounded-retry-loop']['severity'] = s
        def set_duplicate(v, s): v['notes']['unbounded-retry-loop']['duplicate-status'] = s
        def get_status(r): return r.verdict.status
        def get_severity(r): return r.notes['unbounded-retry-loop'].severity
        def get_duplicate(r): return r.notes['unbounded-retry-loop'].duplicate_status
        for alias_, put, get in ((rf.Status, set_status, get_status),
                                 (rf.Severity, set_severity, get_severity),
                                 (rf.DuplicateStatus, set_duplicate, get_duplicate)):
            for value in typing.get_args(alias_):
                v = example()
                put(v, value)
                decoded = review.decode(v)
                print(value, get(decoded) == value, review.encode(decoded) == v)
        "#);
    assert_eq!(
        out,
        "approve True True\n\
         comment True True\n\
         reject-changes True True\n\
         blocker True True\n\
         high True True\n\
         medium True True\n\
         low True True\n\
         duplicate True True\n\
         not-found True True\n\
         unknown True True\n"
    );
}

/// `pre_existing_issues` is the field's name, not its key, and so as a key
/// it is unknown -- beside the real key or in its place.
#[test]
fn a_fields_own_name_is_unknown_when_it_has_an_alias() {
    let out = run(r#"
        v = example()
        v['pre_existing_issues'] = v.pop('pre-existing-issues')
        print(problems(v))
        v = example()
        v['pre_existing_issues'] = {}
        print(problems(v))
        "#);
    assert_eq!(
        out,
        "$.pre_existing_issues: unknown key; that field's key is \"pre-existing-issues\"; \
         $.pre-existing-issues: missing required key\n\
         $.pre_existing_issues: unknown key; that field's key is \"pre-existing-issues\"\n"
    );
}

/// `duplicate-status` and `duplicate-reference` are both required: the one
/// never nullable, the other nullable and still required.
#[test]
fn a_notes_duplicate_fields_are_required() {
    let out = run(r#"
        for key in ('duplicate-status', 'duplicate-reference'):
            v = example()
            del v['notes']['unbounded-retry-loop'][key]
            print(problems(v))
        "#);
    assert_eq!(
        out,
        "$.notes['unbounded-retry-loop'].duplicate-status: missing required key\n\
         $.notes['unbounded-retry-loop'].duplicate-reference: missing required key\n"
    );
}

/// `null` is a value only where the type includes `None`.
#[test]
fn null_is_accepted_only_where_the_type_includes_none() {
    let out = run(r#"
        v = example()
        v['pre-existing-issues']['missing-client-timeout']['duplicate-reference'] = None
        print(problems(v))
        for key in ('location', 'severity'):
            v = example()
            v['notes']['unbounded-retry-loop'][key] = None
            print(problems(v))
        "#);
    assert_eq!(
        out,
        "decoded\n\
         $.notes['unbounded-retry-loop'].location: expected a string, not null\n\
         $.notes['unbounded-retry-loop'].severity: expected one of \"blocker\", \"high\", \
         \"medium\", \"low\", not null\n"
    );
}

/// A question's location may be `null`, and may not be left out: the field
/// is required-but-nullable, not optional.
#[test]
fn a_questions_location_is_required_but_nullable() {
    let out = run(r#"
        v = example()
        print(problems(v), review.decode(v).questions['intended-retry-budget'].location)
        del v['questions']['intended-retry-budget']['location']
        print(problems(v))
        "#);
    assert_eq!(
        out,
        "decoded None\n\
         $.questions['intended-retry-budget'].location: missing required key\n"
    );
}

/// Of every key anywhere in the example, `questions` is the only one whose
/// omission decodes, and it gives an empty map; a missing `verdict` is a
/// missing required key.
#[test]
fn only_questions_may_be_omitted() {
    let out = run(r#"
        places = [(), ('verdict',), ('notes', 'unbounded-retry-loop'),
                  ('pre-existing-issues', 'missing-client-timeout'),
                  ('questions', 'intended-retry-budget')]
        accepted = []
        for place in places:
            container = EXAMPLE
            for step in place:
                container = container[step]
            for key in container:
                v = example()
                target = v
                for step in place:
                    target = target[step]
                del target[key]
                if problems(v) == 'decoded':
                    accepted.append((*place, key))
        print(accepted)
        v = example()
        del v['questions']
        print(review.decode(v).questions)
        v = example()
        del v['verdict']
        print(problems(v))
        "#);
    assert_eq!(
        out,
        "[('questions',)]\n\
         {}\n\
         $.verdict: missing required key\n"
    );
}

/// An omitted `questions` takes its `default_factory`, once per instance.
#[test]
fn decoded_instances_never_share_a_default() {
    let out = run(r#"
        v = example()
        del v['questions']
        a, b = review.decode(v), review.decode(v)
        print(a.questions is not b.questions, a.questions == b.questions == {})
        a.questions['added'] = None
        print(b.questions)
        "#);
    assert_eq!(out, "True True\n{}\n");
}

/// The decoder asserts the shape and nothing more: no verdict is tied to a
/// severity, and a question's id need match no note.
#[test]
fn the_decoder_invents_no_policy() {
    let out = run(r#"
        v = example()
        v['notes']['unbounded-retry-loop']['severity'] = 'low'
        v['pre-existing-issues'] = {}
        print(problems(v), review.decode(v).verdict.status)
        v = example()
        v['questions'] = {'matches-no-note': {'location': None, 'message': 'Why?'}}
        print(problems(v))
        "#);
    assert_eq!(out, "decoded reject-changes\ndecoded\n");
}

/// A value with several problems reports each with its path, in the order
/// the value holds them, and a value with more than `PROBLEMS_MAX` lists that
/// many and counts the rest.
#[test]
fn every_problem_is_reported_with_its_path() {
    let out = run(r#"
        v = example()
        del v['verdict']['message']
        v['notes']['unbounded-retry-loop']['location'] = 42
        v['notes']['unbounded-retry-loop']['severity'] = 'critical'
        v['pre-existing-issues']['missing-client-timeout']['duplicate-status'] = None
        v['questions']['intended-retry-budget']['extra'] = True
        try:
            review.decode(v)
        except DecodeError as e:
            print(e)
        many = example()
        many['notes'] = {f'n{i}': {} for i in range(30)}
        try:
            review.decode(many)
        except DecodeError as e:
            lines = str(e).splitlines()
            print(len(e.problems), e.more, schema.PROBLEMS_MAX, lines[0], '|', lines[-1])
        "#);
    assert_eq!(
        out,
        "5 problems decoding ReviewResult:\n  \
         $.verdict.message: missing required key\n  \
         $.notes['unbounded-retry-loop'].location: expected a string, not an integer\n  \
         $.notes['unbounded-retry-loop'].severity: expected one of \"blocker\", \"high\", \
         \"medium\", \"low\", not \"critical\"\n  \
         $.pre-existing-issues['missing-client-timeout'].duplicate-status: expected one of \
         \"duplicate\", \"not-found\", \"unknown\", not null\n  \
         $.questions['intended-retry-budget'].extra: unknown key\n\
         20 130 20 150 problems decoding ReviewResult: |   ... and 130 more\n"
    );
}

/// A type outside the set fails when it is declared, naming the field it is
/// in -- one nested in another dataclass by the innermost -- and so does a
/// hint that does not resolve in its module.
#[test]
fn a_type_outside_the_set_fails_at_declaration_naming_the_field() {
    let out = run(r#"
        @dataclass
        class Blob:
            data: bytes
        @dataclass
        class Tags:
            tags: set[str]
        class Plain:
            pass
        @dataclass
        class Holder:
            thing: Plain
        @dataclass
        class Outer:
            inner: list[Tags]
        late = module('late', 'from __future__ import annotations\n'
                              'from dataclasses import dataclass\n'
                              '@dataclass\n'
                              'class Late:\n'
                              '    fine: int\n'
                              '    thing: NoSuchType\n')
        for t in (Blob, Tags, Holder, Outer, late.Late):
            try:
                declare(t)
                print('declared', t)
            except TypeError as e:
                print(str(e).split(', which is outside')[0])
        "#);
    assert_eq!(
        out,
        "outrig.schema cannot take bytes (field 'data' of Blob)\n\
         outrig.schema cannot take set[str] (field 'tags' of Tags)\n\
         outrig.schema cannot take Plain (field 'thing' of Holder)\n\
         outrig.schema cannot take set[str] (field 'tags' of Tags)\n\
         outrig.schema cannot take Late, whose field types cannot be resolved: NameError: name \
         'NoSuchType' is not defined (field 'thing')\n"
    );
}

/// The markers are refused where they cannot mean anything, and so is a
/// dataclass decoding could not build.
#[test]
fn a_declaration_the_decoder_could_not_honor_is_refused() {
    let out = run(r#"
        @dataclass
        class Nullable:
            kind: Literal['a', None]
        @dataclass
        class Fractional:
            kind: Literal[1.5]
        @dataclass
        class Nested:
            names: list[Annotated[str, alias('name')]]
        @dataclass
        class Clash:
            first: Annotated[str, alias('second')]
            second: str
        @dataclass
        class Twice:
            text: Annotated[str, doc('one'), doc('two')]
        @dataclass
        class Unset:
            counted: int = dataclasses.field(default=0, init=False)
        for t in (Nullable, Fractional, Nested, Clash, Twice, Unset):
            try:
                declare(t)
                print('declared', t)
            except TypeError as e:
                print(e)
        "#);
    assert_eq!(
        out,
        "outrig.schema cannot take Literal['a', None] (field 'kind' of Nullable), but a Literal \
         takes only str, int and bool values; for null, write Literal[...] | None\n\
         outrig.schema cannot take Literal[1.5] (field 'kind' of Fractional), but a Literal \
         takes only str, int and bool values\n\
         outrig.schema cannot take Annotated[str, alias('name')] (field 'names' of Nested), but \
         alias() names a field's key, and is only allowed in the annotation of a dataclass \
         field itself\n\
         outrig.schema cannot take Clash (field 'second' of Clash), whose JSON key 'second' is \
         already field 'first''s\n\
         outrig.schema cannot take Annotated[str, doc('one'), doc('two')] (field 'text' of \
         Twice), which has more than one doc()\n\
         outrig.schema cannot take Unset (field 'counted' of Unset), which is init=False, so \
         decoding cannot set it\n"
    );
}

/// A dataclass made at runtime has no source; it declares from its fields
/// alone, decodes, and renders.
#[test]
fn a_dataclass_built_at_runtime_declares_decodes_and_renders() {
    let out = run(r#"
        import inspect
        Made = dataclasses.make_dataclass('Made', [
            ('kind', Annotated[Literal['a', 'b'], doc('Which one.')]),
            ('tags', Annotated[list[str], alias('the-tags')]),
            ('count', int, dataclasses.field(default=0)),
        ], frozen=True)
        try:
            inspect.getsource(Made)
        except (OSError, TypeError):
            print('no source')
        made = declare(Made)
        print(made.decode({'kind': 'a', 'the-tags': ['x']}))
        print(problems({'kind': 'c', 'tags': []}, made))
        print(json.dumps(made.json_schema()))
        "#);
    assert_eq!(
        out,
        "no source\n\
         Made(kind='a', tags=['x'], count=0)\n\
         $.kind: expected one of \"a\", \"b\", not \"c\"; $.tags: unknown key; that field's key \
         is \"the-tags\"; $.the-tags: missing required key\n\
         {\"type\": \"object\", \"properties\": {\"kind\": {\"description\": \"Which one.\", \
         \"enum\": [\"a\", \"b\"]}, \"the-tags\": {\"type\": \"array\", \"items\": {\"type\": \
         \"string\"}}, \"count\": {\"type\": \"integer\"}}, \"required\": [\"kind\", \
         \"the-tags\"], \"additionalProperties\": false}\n"
    );
}

/// A value decodes against a union when exactly one member takes it, or when
/// every member that does builds the same value; otherwise the problem says
/// which. A refusal is worded by the one member of the value's kind, when
/// there is one.
#[test]
fn a_union_decodes_only_what_one_member_takes() {
    let out = run(r#"
        @dataclass(frozen=True)
        class A:
            x: int
        @dataclass(frozen=True)
        class B:
            x: int
        @dataclass(frozen=True)
        class C:
            y: str
        print(problems({'x': 1}, declare(A | B)))
        print(declare(A | C).decode({'y': 'z'}), declare(A | C).decode({'x': 1}))
        either = declare(int | float)
        print(repr(either.decode(3)), repr(either.decode(3.5)))
        print(problems({'x': 'one'}, declare(Optional[A])))
        print(problems([1], declare(str | int)))
        print(problems({'z': 1}, declare(A | C)))
        "#);
    assert_eq!(
        out,
        "$: is ambiguous: it decodes as each of A, B\n\
         C(y='z') A(x=1)\n\
         3 3.5\n\
         $.x: expected an integer, not a string\n\
         $: expected a string or an integer, not an array\n\
         $: matches none of A | C; $.z: as A: unknown key; $.x: as A: missing required key; \
         $.z: as C: unknown key; $.y: as C: missing required key\n"
    );
}

/// A value only one member of a union takes is that member's, without
/// comparing it to anything: a dataclass whose `__eq__` raises, or never
/// answers equal, decodes as `T | None` as it does as `T`.
#[test]
fn a_union_takes_its_one_members_value_uncompared() {
    let out = run(r#"
        @dataclass(eq=False)
        class Touchy:
            x: int
            def __eq__(self, other):
                raise AssertionError('compared')
        @dataclass(eq=False)
        class Unequal:
            x: int
            def __eq__(self, other):
                return False
        for t in (Touchy, Unequal):
            print(declare(t).decode({'x': 1}).x, declare(t | None).decode({'x': 1}).x,
                  declare(Optional[t]).decode(None))
        "#);
    assert_eq!(out, "1 1 None\n1 1 None\n");
}

/// Scalars match by JSON kind exactly: `true` is not `1` and `1` is not
/// `true`, while an integer passes as a float and stays an integer.
#[test]
fn scalars_and_literals_match_by_kind() {
    let out = run(r#"
        print(problems(True, declare(int)))
        print(problems(1, declare(bool)))
        print(repr(declare(float).decode(2)), problems(float('nan'), declare(float)))
        print(problems(True, declare(Literal[1])))
        print(problems(1, declare(Literal[True])))
        print(problems('1', declare(Literal[1])))
        "#);
    assert_eq!(
        out,
        "$: expected an integer, not true\n\
         $: expected true or false, not an integer\n\
         2 $: expected a finite number\n\
         $: expected one of 1, not true\n\
         $: expected one of true, not 1\n\
         $: expected one of 1, not \"1\"\n"
    );
}

/// `encode` is the inverse of `decode`, under the same keys, and refuses an
/// instance that is not of its type, naming where.
#[test]
fn encode_gives_what_decode_takes_back() {
    let out = run(r#"
        result = review.decode(example())
        print(review.encode(result) == EXAMPLE, review.decode(review.encode(result)) == result)
        bad = dataclasses.replace(result, verdict=Verdict(status='maybe', message='m'))
        try:
            review.encode(bad)
        except TypeError as e:
            print(e)
        "#);
    assert_eq!(
        out,
        "True True\n\
         1 problem encoding ReviewResult:\n  \
         $.verdict.status: expected Literal['approve', 'comment', 'reject-changes'], not \
         'maybe'\n"
    );
}

/// `help(outrig.schema)` documents the way to declare, decode, encode and
/// render, within what a kernel's `help()` shows.
#[test]
fn help_documents_the_schema() {
    let out = run(r#"
        import pydoc
        text = pydoc.render_doc(schema, renderer=pydoc.plaintext)
        names = ('declare(t)', 'decode(self, value)', 'encode(self, value)', 'json_schema(self)',
                 'text(self)', 'doc(text)', 'alias(name)', 'class DecodeError', 'class Problem',
                 'PROBLEMS_MAX = 20')
        print([name for name in names if name not in text], len(text) <= 8 * 1024)
        "#);
    assert_eq!(out, "[] True\n");
}

/// `help(outrig.skills)` says what a skill is to the agent within what a kernel's `help()` shows,
/// naming the classes it leaves to `help()` of their own, and on the host, where no session
/// serves skills, each function says so.
#[test]
fn help_documents_skills_and_the_host_has_none() {
    let out = run(r#"
        import pydoc
        text = pydoc.render_doc(outrig.skills, renderer=pydoc.plaintext)
        names = ('read(name)', 'reload(name)', 'catalog()', 'invoke(name, text=None',
                 'params(name)', 'class SkillError', 'Invocation', 'SkillNeedsClarification',
                 'Origin', 'importlib.resources.files', 'requires-python')
        print([name for name in names if name not in text], len(text) <= 8 * 1024)
        calls = (lambda: outrig.skills.read("a"), outrig.skills.catalog,
                 lambda: outrig.skills.invoke("a", "x"), lambda: outrig.skills.params("a"))
        for call in calls:
            try:
                call()
            except RuntimeError as e:
                print(e)
        "#);
    let outside = "outrig.skills reaches the session's skills, which only an agent's kernel has, \
                   and this Python is not one\n";
    assert_eq!(out, format!("[] True\n{}", outside.repeat(4)));
}

/// `@outrig.agent` declares on the host as it does in a kernel -- the
/// maintainer's `analyze_code` against `ReviewResult`, checked as written --
/// and a call there says that it needs an agent's kernel, sending nothing.
#[test]
fn a_declared_function_declares_on_the_host_and_a_call_says_it_needs_a_kernel() {
    let out = run(r#"
        import inspect
        @outrig.agent
        async def analyze_code(section: str) -> ReviewResult:
            """Review one section of a unified diff for correctness and safety."""
            ...
        print(inspect.iscoroutinefunction(analyze_code), analyze_code.__outrig_agent__.qualname,
              analyze_code.__outrig_agent__.digest is None)
        try:
            analyze_code('diff')
        except RuntimeError as e:
            print(e)
        try:
            @outrig.agent
            async def nameless(section: str) -> ReviewResult:
                ...
        except TypeError as e:
            print(e)
        "#);
    assert_eq!(
        out,
        "False analyze_code True\n\
         a call to __main__.analyze_code runs in an agent's kernel, where OutRig runs agent \
         code, and this Python is not one\n\
         __main__.nameless has no docstring, which is what a declaration tells its child\n"
    );
}

/// What every test of a type crossing to a child starts with: `crossed(t)` describes `t` as a
/// program on the host does, passes the description through JSON, as the connection does, and
/// makes the classes again as a child's kernel does, returning the type it names and the classes
/// by name.
const CROSSING: &str = r#"
from outrig import _agents

def through_json(value):
    return json.loads(json.dumps(value, allow_nan=False))

def rebuilt(table, module, inputs={}):
    classes, _, inputs = _agents.rebuilt(
        {'classes': through_json(table), 'channels': {}, 'inputs': through_json(inputs)}, module)
    return {cls.__name__: cls for cls in classes}, inputs

def crossed(t):
    table = {}
    described = through_json(_agents.described(t, table))
    made, _ = rebuilt(table, 'outrig_session_c1')
    return _agents.typed(described, made), made
"#;

/// The maintainer's `ReviewResult` crosses as a description and is made again with the schema
/// text the original renders, decoding the example into classes of its own -- frozen and
/// keyword-only as declared, an omitted `questions` a fresh empty map each time -- that encode to
/// the JSON the original gives.
#[test]
fn a_type_crosses_as_a_description_and_renders_alike() {
    let out = run(&format!(
        "{CROSSING}\n{}",
        py(r#"
        t, made = crossed(ReviewResult)
        print(sorted(made), t is made['ReviewResult'], t is not ReviewResult)
        print(declare(t).text() == review.text())
        result = declare(t).decode(example())
        print(type(result.verdict).__name__, type(result).__module__,
              declare(t).encode(result) == review.encode(review.decode(example())))
        try:
            result.verdict = None
        except dataclasses.FrozenInstanceError:
            print('frozen', all(f.kw_only for f in dataclasses.fields(made['Note'])))
        bare = example()
        bare.pop('questions', None)
        a, b = declare(t).decode(bare), declare(t).decode(bare)
        print(a.questions, a.questions is not b.questions)
        print(problems({**example(), 'pre_existing_issues': {}}, declare(t)))
        "#)
    ));
    assert_eq!(
        out,
        "['Note', 'Question', 'ReviewResult', 'Verdict'] True True\n\
         True\n\
         Verdict outrig_session_c1 True\n\
         frozen True\n\
         {} True\n\
         $.pre_existing_issues: unknown key; that field's key is \"pre-existing-issues\"\n"
    );
}

/// A type that refers to itself crosses, and its classes are made again referring to themselves:
/// the schema text is the original's, and a nested value decodes into nested instances, each
/// with a fresh default.
#[test]
fn a_type_that_refers_to_itself_crosses() {
    let out = run(&format!(
        "{CROSSING}\n{}",
        py(r#"
        trees = module('trees', '''
        from __future__ import annotations
        from dataclasses import dataclass, field
        @dataclass
        class Tree:
            name: str
            children: list[Tree] = field(default_factory=list)
        ''')
        t, made = crossed(trees.Tree)
        print(declare(t).text() == declare(trees.Tree).text())
        tree = declare(t).decode({'name': 'a', 'children': [{'name': 'b'}]})
        print(type(tree.children[0]) is t, tree.children[0].children, tree.children[0].name)
        "#)
    ));
    assert_eq!(out, "True\nTrue [] b\n");
}

/// Defaults cross as values: a scalar as itself, a mutable one and a `default_factory`'s value
/// copied for each instance, and a dataclass default made an instance of the class made again --
/// not left a dict -- so an instance built without it encodes. A `doc()` inside a field's type
/// crosses too. A factory whose value is outside the subset, and one that raises, are refused
/// naming the field.
#[test]
fn defaults_cross_as_values_and_a_factory_outside_the_subset_is_refused() {
    let out = run(&format!(
        "{CROSSING}\n{}",
        py(r#"
        settings = module('settings', '''
        from dataclasses import dataclass, field
        from typing import Annotated, Optional
        from outrig.schema import doc
        @dataclass(frozen=True)
        class Point:
            x: int = 0
            y: int = 0
        @dataclass
        class Settings:
            origin: Point = field(default_factory=Point)
            tags: list[str] = field(default_factory=lambda: ['a'])
            scale: float = 1.5
            label: Optional[str] = None
            marks: Annotated[list[Annotated[str, doc('a mark')]], doc('the marks')] = field(
                default_factory=list)
        @dataclass
        class Bag:
            items: list[str] = field(default_factory=lambda: {'a'})
        def broken():
            raise OSError('no')
        @dataclass
        class Broken:
            items: list[str] = field(default_factory=broken)
        ''')
        t, made = crossed(settings.Settings)
        one, two = made['Settings'](), made['Settings']()
        print(type(one.origin) is made['Point'], one.origin == made['Point'](), one.tags,
              one.scale, one.label)
        print(one.tags is not two.tags, declare(t).encode(one))
        print(declare(t).text() == declare(settings.Settings).text())
        for cls in (settings.Bag, settings.Broken):
            try:
                _agents.described(cls, {})
            except TypeError as e:
                print(str(e).splitlines()[0])
        "#)
    ));
    assert_eq!(
        out,
        "True True ['a'] 1.5 None\n\
         True {'origin': {'x': 0, 'y': 0}, 'tags': ['a'], 'scale': 1.5, 'label': None, \
         'marks': []}\n\
         True\n\
         the default of field 'items' of settings.Bag cannot cross to a child as data: 1 problem \
         encoding list[str]:\n\
         the default_factory of field 'items' of settings.Broken raised OSError: no\n"
    );
}

/// An agent class's generated message crosses frozen, under its qualified name, its keyword-only
/// parameter keyword-only and its mutable default copied for each message; and an input crosses
/// tagged where its lists, dicts and dataclasses are, made again of the classes made again -- a
/// dict beside them left a dict.
#[test]
fn a_generated_message_and_an_input_cross() {
    let out = run(&format!(
        "{CROSSING}\n{}",
        py(r#"
        @dataclass(frozen=True)
        class Row:
            n: int
        class Foo(outrig.Agent):
            """Foo."""
            @outrig.agent
            async def buzz(self, foo: int, bar: list[str] = [], *, row: Row = Row(1)) -> str:
                """Buzz."""
                ...
        t, made = crossed(Foo.FooBuzzMessage)
        one, two = t(foo=1), t(foo=2)
        print(t.__qualname__ == Foo.FooBuzzMessage.__qualname__, one.bar is not two.bar,
              one.row == made['Row'](1), [f.name for f in dataclasses.fields(t) if f.kw_only])
        try:
            one.foo = 3
        except dataclasses.FrozenInstanceError:
            print('frozen')
        value = [Row(2), {'a': 1}, 3]
        table = {}
        _agents.described(Row, table)
        made, inputs = rebuilt(table, 'outrig_session_c2', {'rows': _agents.tagged(value)})
        back = inputs['rows']
        print(type(back[0]) is made['Row'], back[0].n, back[1], back[2])
        "#)
    ));
    assert_eq!(
        out,
        "True True True ['row']\n\
         frozen\n\
         True 2 {'a': 1} 3\n"
    );
}

/// A check builds nothing: a dataclass's `__post_init__` does not run, the problems are those a
/// decode finds -- a missing field named by its path -- and a union two classes would both
/// take passes, left to the decode that builds it. What an external channel's reader thread
/// runs on a typed body (`0003-51`).
#[test]
fn a_check_finds_a_decodes_problems_and_builds_nothing() {
    let out = run(r#"
        built = []
        @dataclass
        class Point:
            x: int
            y: int
            def __post_init__(self):
                built.append(self)
        @dataclass
        class Pair:
            x: int
            y: int
        point = declare(Point)
        print(list(map(str, point._checking({'x': 1, 'y': 2}).found)), built)
        print(list(map(str, point._checking({'x': 1}).found)), built)
        print(list(map(str, declare(list[Point])._checking([{'x': 1, 'y': 'a'}]).found)))
        either = declare(Point | Pair)
        print(list(map(str, either._checking({'x': 1, 'y': 2}).found)), built)
        print(problems({'x': 1, 'y': 2}, either))
        "#);
    assert_eq!(
        out,
        "[] []\n\
         ['$.y: missing required key'] []\n\
         ['$[0].y: expected an integer, not a string']\n\
         [] []\n\
         $: is ambiguous: it decodes as each of Point, Pair\n"
    );
}

/// Untyped JSON takes any JSON value and copies it, refusing only what is not JSON: a
/// non-finite number, a key that is not a string, a value of another type, nesting past the
/// host parser's 128. Its schema is `{}`, and it is named `JSON`.
#[test]
fn untyped_json_takes_any_json_value_and_copies_it() {
    let out = run(r#"
        any_json = schema._contract((schema._JSON,), 'a channel cannot take')
        value = {'a': [1, 2.5, None, True, {'b': 'c'}]}
        copied = any_json.decode(value)
        print(copied == value, copied is not value, copied['a'] is not value['a'])
        print(any_json.encode('text'), any_json.json_schema(), schema._describe(schema._JSON))
        for bad in (float('nan'), {1: 2}, (1, 2), [object()]):
            print(any_json._encoding(bad)[1].listing())
        deep = []
        for _ in range(130):
            deep = [deep]
        print(problems(deep, any_json).split(': ', 1)[1])
        "#);
    assert_eq!(
        out,
        "True True True\n\
         text {} JSON\n  \
         $: expected a finite number, not nan\n  \
         $: expected string keys, not int\n  \
         $: expected JSON, not tuple\n  \
         $[0]: expected JSON, not object\n\
         nests past 128 levels\n"
    );
}

#[test]
fn question_names_are_optional_and_do_not_require_kebab_case() {
    assert_eq!(
        run(r#"
        from outrig._questions import Question
        from dataclasses import asdict
        for name in (None, '', 'target-branch', 'Target branch / 🦀'):
            q = Question('pick', name=name)
            q._validate()
            print(asdict(q)['name'])
        for name in (42, 'bad\nname', 'bad\x1bname', 'bad\x9bname'):
            try: Question('pick', name=name)._validate()
            except (TypeError, ValueError) as e: print(type(e).__name__)
        "#),
        "None\n\ntarget-branch\nTarget branch / 🦀\nTypeError\nValueError\nValueError\nValueError\n"
    );
}

#[test]
fn question_future_reads_acknowledge_but_readiness_and_cancellation_do_not() {
    assert_eq!(
        run(r#"
        import asyncio, threading
        from types import SimpleNamespace
        from outrig._questions import QuestionHandle
        class Work:
            def __init__(self):
                self.future = asyncio.get_running_loop().create_future()
                self.read = False
                self.instance = None
                self.state = 'waiting'
                self.lock = threading.Lock()
                self.value = self.error = None
            def observed(self): self.read = True
            def finish(self, error=None):
                self.state = 'failed' if error else 'accepted'
                self.error, self.value = error, 'answer'
                if error:
                    self.future.set_exception(error)
                    self.future.exception()
                else: self.future.set_result(self.value)
        async def main():
            for read in ('result', 'exception', 'await'):
                for error in (None, ValueError('declined')):
                    work = Work()
                    h = QuestionHandle(work)
                    view = h.future
                    try: view.result()
                    except asyncio.InvalidStateError: pass
                    assert not work.read
                    work.finish(error)
                    await asyncio.sleep(0)
                    assert view.done() and not work.read
                    if read == 'exception':
                        assert view.exception() is error
                        assert not work.read
                    try:
                        value = await view if read == 'await' else view.result()
                        assert value == 'answer'
                    except ValueError as e: assert e is error
                    assert work.read
            # Standard asyncio waits inspect exception() internally. Test both
            # a pending decline and an already-settled one, with another future
            # still pending so FIRST_EXCEPTION's exception check is exercised.
            for settled in (False, True):
                work = Work()
                h = QuestionHandle(work)
                view = h.future
                other = asyncio.get_running_loop().create_future()
                error = ValueError('declined')
                if settled:
                    work.finish(error)
                    await asyncio.sleep(0)
                else:
                    asyncio.get_running_loop().call_soon(work.finish, error)
                done, pending = await asyncio.wait([view, other],
                                                  return_when=asyncio.FIRST_EXCEPTION)
                assert done == {view} and pending == {other}
                assert view.exception() is error and not work.read
                try: view.result()
                except ValueError as e: assert e is error
                else: raise AssertionError('decline was not preserved')
                assert work.read
                other.cancel()
            work = Work()
            h = QuestionHandle(work)
            task = asyncio.ensure_future(h)
            await asyncio.sleep(0)
            task.cancel()
            try: await task
            except asyncio.CancelledError: pass
            assert not work.future.cancelled() and not work.read
            h.future.cancel()
            work.finish()
            await asyncio.sleep(0)
            assert not work.read
            assert h.future.result() == 'answer' and work.read
            for through_future in (True, False):
                work = Work()
                h = QuestionHandle(work)
                async def wait_on_it():
                    return await (h.future if through_future else h)
                task = asyncio.create_task(wait_on_it())
                await asyncio.sleep(0)
                work.finish()
                asyncio.get_running_loop().call_soon(task.cancel)
                try: await task
                except asyncio.CancelledError: pass
                assert not work.read, ('cancel racing completion', through_future)
            print('reads and cancellation correct')
        asyncio.run(main())
    "#),
        "reads and cancellation correct\n"
    );
}

#[test]
fn owner_question_receipts_survive_cancellation_and_closed_bodies_are_reclaimed() {
    assert_eq!(
        run(r#"
        import asyncio, concurrent.futures
        from types import SimpleNamespace
        from outrig import _host
        class Connection:
            def post(self, *a, **kw):
                self.receipt = concurrent.futures.Future()
                return self.receipt
        def asked(ident):
            return {'t':'question.asked', 'request':ident, 'asker':'primary',
                    'body':{'text':'body', 'choices':[], 'multiple':False, 'other':True}}
        async def main():
            session = SimpleNamespace(_handle=1)
            session.questions = endpoint = _host._Questions(session)
            connection = _host._connection = Connection()
            for n, operation in enumerate(('answer', 'decline', 'cancel'), 1):
                endpoint.push(asked(n))
                q = await endpoint.receive()
                task = asyncio.create_task(q.answer(outrig.Answer(text='yes')) if operation == 'answer'
                                           else getattr(q, operation)())
                await asyncio.sleep(0)
                task.cancel()
                await asyncio.sleep(0)
                assert not connection.receipt.cancelled() and not task.done()
                connection.receipt.set_result({'t':'question.settle'})
                try: await task
                except asyncio.CancelledError: pass
                else: raise AssertionError('cancellation lost')
                assert q.closed and not endpoint.open and not endpoint.pending
            endpoint.push(asked(4))
            q = await endpoint.receive()
            task = asyncio.create_task(q.answer(outrig.Answer(text='invalid')))
            await asyncio.sleep(0)
            task.cancel()
            connection.receipt.set_exception(RuntimeError('invalid answer'))
            try: await task
            except asyncio.CancelledError: pass
            assert not q.closed and q.id in endpoint.open
            endpoint.push({'t':'question.closed', 'request':4})
            for n in range(1000):
                endpoint.push(asked(n))
                endpoint.push({'t':'question.closed', 'request':n})
                assert not endpoint.open and not endpoint.pending
            for n in range(3): endpoint.push(asked(n))
            endpoint.push({'t':'question.closed', 'request':1})
            assert (await endpoint.receive()).id == 0
            assert (await endpoint.receive()).id == 2
            endpoint.push(asked(3))
            endpoint.push({'t':'events.end'})
            assert not endpoint.open and not endpoint.pending
            print('receipts and reclamation correct')
        asyncio.run(main())
    "#),
        "receipts and reclamation correct\n"
    );
}
