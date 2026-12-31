//! Code navigation against a fixture tree using the payload's Python, without a container.

use std::process::Command;

use super::interpreter_tests::Interpreter;
use super::testing::{package, py, python};

const PRELUDE: &str = r#"
import contextlib, io, os, pathlib, shutil, subprocess, sys, time
sys.path.append(sys.argv[1])
from outrig import code
repo = pathlib.Path(sys.argv[3])
os.chdir(sys.argv[2])

def write(path, text):
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding='utf-8')

def available_backends():
    return (False, True) if shutil.which('rg') else (False,)

@contextlib.contextmanager
def search_backend(use_rg):
    original = code._shutil.which
    code._shutil.which = lambda name: None if name == 'rg' and not use_rg else original(name)
    try:
        yield
    finally:
        code._shutil.which = original

def capture(call, *args, **kwargs):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        value = call(*args, **kwargs)
    return value, out.getvalue()

write('sample.rs', '/// A record.\n#[derive(Debug)]\npub struct Record {\n'
      '    pub value: u32,\n}\n\nimpl Record {\n    /// Read it.\n'
      '    pub fn value(&self) -> u32 {\n        let brace = "}"; // {\n'
      '        if true { self.value } else { 0 }\n    }\n}\n')
write('sample.py', '@decorate\ndef outer():\n    def inner():\n        return 3\n'
      '    return inner()\n\nclass Thing:\n    pass\n')
write('sample.md', '# One\nbody\n## Child\nchild body\n# Two\ntail\n')
write('sample.toml', '[one]\na = 1\n\n[[two]]\nb = 2\n')
write('search/a.txt', 'zero\nNeedle alpha\nbridge\nneedle beta\nfour\nfive\nsix\nneedle end\n')
write('search/.hidden/b.txt', 'needle hidden\n')
write('search/binary', '\x00needle\n')
write('search/.git/config', 'needle git\n')
"#;

fn run(body: &str) -> String {
    let fixtures = tempfile::tempdir().expect("tempdir");
    let program = format!("{PRELUDE}\n{}", py(body));
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new(python())
        .args(["-I", "-c", &program])
        .arg(package())
        .arg(fixtures.path())
        .arg(repo)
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

#[test]
fn ranges_are_inclusive_lazy_numbered_and_bounded() {
    run(r#"
        span, text = capture(code.lines, 'sample.rs', 2, 4)
        assert text == 'sample.rs:2-4 of 13 lines\n2: #[derive(Debug)]\n3: pub struct Record {\n4:     pub value: u32,\n', text
        assert (span.path, span.start, span.end) == ('sample.rs', 2, 4)
        assert span.text == '#[derive(Debug)]\npub struct Record {\n    pub value: u32,\n'
        write('long', ('x' * 50 + '\n') * 30)
        span, text = capture(code.lines, 'long', 1, 30, limit=250)
        assert len(text) <= 250, text
        assert span.end > 0
        assert text.endswith(f'[cut at line {span.end}: continue with lines(\'long\', {span.end + 1}, 30)]\n'), text
        write('long', 'changed\n')
        assert span.text == 'changed\n'
        write('unicode', 'λ\u2028x\nlast')
        span, text = capture(code.lines, 'unicode', 1, 1)
        assert span.text == 'λ\u2028x\n' and 'of 2 lines' in text, text
        assert code.Span('unicode', 1, 1, 2, 3).text == '\u2028x'
        "#);
}

#[test]
fn empty_missing_and_out_of_range_files_are_explicit() {
    run(r#"
        write('empty', '')
        for path, start, length in [('empty', 1, 0), ('sample.py', 99, 8)]:
            span, text = capture(code.lines, path, start)
            assert f'{length} lines' in text and 'out of range' in text, text
            assert span.text == '' and span.end < span.start
        for call in (code.lines, code.grep, code.block, code.symbols):
            args = ('needle', 'missing') if call == code.grep else ('missing', 1) if call == code.block else ('missing',)
            try:
                capture(call, *args)
            except FileNotFoundError:
                pass
            else:
                assert False, call
        span, text = capture(code.block, 'sample.rs', 'no such thing')
        assert span is None and text == "no match for 'no such thing' in sample.rs\n"
        span, text = capture(code.block, 'sample.rs', 99)
        assert span is None and '13 lines' in text
        "#);
}

#[test]
fn long_lines_and_small_limits_never_overflow() {
    run(r#"
        write('huge', 'λ' * 97000)
        span, text = capture(code.lines, 'huge')
        assert '[+96500 chars]' in text and len(text) < 600, text
        assert len(span.text) == 97000
        for limit in (1, 20, 100, 500, 1024):
            for call, args in ((code.lines, ('huge',)), (code.grep, ('λ', 'huge')),
                               (code.block, ('sample.rs', 4)), (code.symbols, ('sample.rs',))):
                _, text = capture(call, *args, limit=limit)
                assert len(text) <= limit, (call, limit, text)
        for limit in (0, -1):
            try:
                capture(code.lines, 'huge', limit=limit)
            except ValueError:
                pass
            else:
                assert False
        "#);
}

#[test]
fn blocks_include_attached_lines_and_the_smallest_definition() {
    run(r#"
        cases = [('sample.rs', 'pub value', 1, 5), ('sample.rs', 11, 8, 12),
                 ('sample.py', 'def outer', 1, 5), ('sample.py', 4, 3, 4),
                 ('sample.md', 4, 3, 4), ('sample.md', 2, 1, 4),
                 ('sample.toml', 5, 4, 5)]
        for path, at, start, end in cases:
            span, text = capture(code.block, path, at)
            assert span is not None, text
            assert (span.start, span.end) == (start, end), (path, at, span, text)
        span, text = capture(code.block, 'sample.rs', 1)
        assert span.start == 1 and '#[derive(Debug)]' in span.text
        span, text = capture(code.block, 'sample.rs', 4, limit=140)
        assert span.end < 5 and f'[cut at line {span.end}:' in text, text
        "#);
}

#[test]
fn lexical_navigation_ignores_strings_and_includes_multiline_prefixes() {
    run(r###"
        write('tricky.rs', '/** Docs.\n * More.\n */\n#[derive(\n    Debug,\n)]\n'
              'pub struct Multi {\n    value: u32,\n}\n'
              'fn raw() {\n    let s = r##\" } { \"##;\n    let c = \'}\';\n}\n'
              'macro_rules! mac { () => {} }\n')
        span, text = capture(code.block, 'tricky.rs', 8)
        assert (span.start, span.end) == (1, 9), text
        span, text = capture(code.block, 'tricky.rs', 11)
        assert (span.start, span.end) == (10, 13), text
        values, text = capture(code.symbols, 'tricky.rs')
        assert [s.name for s in values] == ['Multi', 'raw', 'mac'], text
        write('tricky.py', '"""\ndef phantom():\n"""\n@decorate(\n    "x",\n)\n'
              'def real(\n    arg,\n):\n    return arg\n')
        values, text = capture(code.symbols, 'tricky.py')
        assert [s.name for s in values] == ['real'], text
        span, text = capture(code.block, 'tricky.py', 10)
        assert (span.start, span.end) == (4, 10), text
        write('generic.rs', 'impl<T> Thing<T> {\n    fn get(&self) {}\n}\n')
        values, text = capture(code.symbols, 'generic.rs')
        assert [s.name for s in values] == ['Thing'], text
        write('unknown.lang', 'function main() {\n    work();\n}\n')
        span, text = capture(code.block, 'unknown.lang', 2)
        assert (span.start, span.end) == (1, 3), text
        write('quoted.js', "function example() {\n  const text = 'a } brace';\n}\n")
        span, text = capture(code.block, 'quoted.js', 2)
        assert (span.start, span.end) == (1, 3), text
        write('multi.py', 'def f():\n    """doc\nnot code\n"""\n    return 3\n')
        span, text = capture(code.block, 'multi.py', 5)
        assert (span.start, span.end) == (1, 5), text
        write('tricky.md', '# Real\n```python\n# not a heading\n```\n## Child\nbody\n')
        values, text = capture(code.symbols, 'tricky.md')
        assert [s.name for s in values] == ['Real', 'Child'], text
        write('tricky.toml', '[real]\ns = """\n[not_a_table]\n"""\n[next]\n')
        values, text = capture(code.symbols, 'tricky.toml')
        assert [s.name for s in values] == ['real', 'next'], text
        write('indented.toml', '  [table]\nvalue = 1\n')
        values, text = capture(code.symbols, 'indented.toml')
        assert [s.name for s in values] == ['table'], text
        "###);
}

#[test]
fn symbols_have_spans_name_selections_and_compact_reprs() {
    run(r#"
        for path, names, starts in [('sample.rs', ['Record', 'Record'], [3, 7]),
                                    ('sample.py', ['outer', 'Thing'], [2, 7]),
                                    ('sample.md', ['One', 'Child', 'Two'], [1, 3, 5]),
                                    ('sample.toml', ['one', 'two'], [1, 4])]:
            values, text = capture(code.symbols, path)
            assert isinstance(values, list)
            assert [s.name for s in values] == names, text
            assert [s.selection.start for s in values] == starts, text
            assert all(s.selection.text == s.name for s in values)
            assert all(s.backend == 'lexical' and s.signature and s.parent is None for s in values)
            assert len(repr(values).splitlines()) == 1 and len(repr(values)) < 100
        "#);
}

#[test]
fn search_groups_context_and_summarizes_instead_of_truncating_matches() {
    run(r#"
        matches, text = capture(code.grep, 'needle', 'search/a.txt', context=1, ignore_case=True)
        assert [(m.line, m.text) for m in matches] == [(2, 'Needle alpha'), (4, 'needle beta'), (8, 'needle end')]
        assert '1-zero\n2:Needle alpha\n3-bridge\n4:needle beta\n5-four\n--\n7-six\n8:needle end\n' in text, text
        assert text.count('3-bridge') == 1, text
        matches, text = capture(code.grep, 'needle', 'search/a.txt', context=1, before=0, after=2)
        assert '1-zero' not in text and '6-five' in text, text
        matches, text = capture(code.grep, 'absent', 'search')
        assert matches == [] and '0 matches' in text, text
        write('many', 'needle\n' * 200)
        matches, text = capture(code.grep, 'needle', 'many', limit=150)
        assert len(matches) == 200 and len(text) <= 150, text
        assert 'many: 200' in text and 'narrow' in text and '1:needle' not in text, text
        assert len(repr(matches).splitlines()) == 1 and len(repr(matches)) < 100
        "#);
}

#[test]
fn python_walk_skips_binary_dependencies_and_git_but_searches_hidden_files() {
    run(r#"
        for name in ('target', 'node_modules', '__pycache__', '.venv'):
            write(f'search/{name}/skip', 'needle\n')
        original = os.environ['PATH']
        os.environ['PATH'] = ''
        try:
            matches, text = capture(code.grep, 'needle', 'search', ignore_case=True)
            assert [(m.path, m.line) for m in matches] == [('search/.hidden/b.txt', 1), ('search/a.txt', 2), ('search/a.txt', 4), ('search/a.txt', 8)], text
            assert '(python+walk)' in text, text
            matches, text = capture(code.grep, 'needle', 'search', fixed=True, glob='*.txt')
            assert len(matches) == 3, text
        finally:
            os.environ['PATH'] = original
        "#);
}

#[test]
fn git_fallback_and_rg_agree_on_matches_and_context() {
    run(r#"
        git, rg = shutil.which('git'), shutil.which('rg')
        assert git, 'git is required by the repository tests'
        shutil.rmtree('search/.git')
        subprocess.run([git, 'init', '-q', 'search'], check=True)
        write('search/.gitignore', 'ignored.txt\n')
        write('search/ignored.txt', 'needle ignored\n')
        write('search/tracked.txt', 'needle tracked\n')
        subprocess.run([git, '-C', 'search', 'add', 'tracked.txt'], check=True)
        write('search/deleted.txt', 'needle deleted\n')
        subprocess.run([git, '-C', 'search', 'add', 'deleted.txt'], check=True)
        pathlib.Path('search/deleted.txt').unlink()
        pathlib.Path('only-git').mkdir()
        pathlib.Path('only-git/git').symlink_to(git)
        original = os.environ['PATH']
        for options in ({}, {'ignore_case': True}, {'fixed': True, 'context': 1},
                        {'glob': '*.txt', 'before': 1, 'after': 2}, {'glob': '!a.txt'}):
            try:
                os.environ['PATH'] = str(pathlib.Path('only-git').resolve())
                slow, text = capture(code.grep, 'needle', 'search', **options)
                assert '(python+git)' in text and all('ignored' not in m.path for m in slow), text
                if rg:
                    os.environ['PATH'] = original
                    fast, fast_text = capture(code.grep, 'needle', 'search', **options)
                    assert [(m.path, m.line, m.text) for m in slow] == [(m.path, m.line, m.text) for m in fast], (text, fast_text)
                    assert text.replace('python+git', 'rg') == fast_text, (text, fast_text)
            finally:
                os.environ['PATH'] = original
        if not rg:
            print('rg unavailable: parity portion skipped; git fallback tested')
        "#);
}

/// A generous automated ceiling catches accidental repeated tree reads; the sub-second
/// acceptance measurement is reported separately, not made sensitive to a loaded CI host.
#[test]
fn python_search_scans_the_repository_once() {
    let output = run(r#"
        original_which = code._shutil.which
        code._shutil.which = lambda name: None if name == 'rg' else original_which(name)
        start = time.monotonic()
        matches, text = capture(code.grep, 'pub struct', repo / 'crates', fixed=True)
        elapsed = time.monotonic() - start
        assert len(matches) > 100, text
        assert elapsed < 10, elapsed
        print(f'pure-Python crates/ search: {elapsed:.3f}s')
        "#);
    eprint!("{output}");
}

#[test]
fn kernel_help_fits_and_a_trailing_search_echoes_one_line() {
    let mut kernel = Interpreter::start();
    let help = kernel.output(
        1,
        "import outrig
help(outrig.code)",
    );
    assert!(!help.contains("[help cut at"), "{help}");
    for name in ["lines(", "grep(", "block(", "symbols(", "class Span"] {
        assert!(help.contains(name), "{help}");
    }
    let fixture = tempfile::NamedTempFile::new().expect("fixture");
    std::fs::write(fixture.path(), "needle\n".repeat(100)).expect("write");
    let source = format!(
        "outrig.code.grep('needle', {:?}, limit=200)",
        fixture.path()
    );
    let output = kernel.output(2, &source);
    assert!(
        output.ends_with("<100 matches; index or iterate for locations>\n"),
        "{output}"
    );
    assert!(!output.contains("repr cut"), "{output}");
}

#[test]
fn unicode_renderings_budget_bytes_and_preserve_continuations_and_footers() {
    run(r#"
        import re
        path = '源码😀.py'
        write(path, 'def example():\n' + ('    value = "' + '漢😀' * 100 + '"\n') * 100)
        for limit in (1, 2, 3, 4, 50, 1000, code.LIMIT):
            for call, args in ((code.lines, (path,)), (code.block, (path, 2)),
                               (code.grep, ('漢', path)), (code.symbols, (path,))):
                result, text = capture(call, *args, limit=limit)
                assert len(text.encode('utf-8')) <= limit, (call, limit, len(text.encode()))
                assert '\ufffd' not in text, text
                if call in (code.lines, code.block):
                    shown = [int(n) for n in re.findall(r'^(\d+):', text, re.M)]
                    assert result.end == (shown[-1] if shown else result.start - 1), (result, text)
                    if limit >= 1000:
                        assert text.endswith(f'[cut at line {result.end}: continue with lines({path!r}, {result.end + 1}, 101)]\n'), text
                elif call == code.grep and limit >= 1000:
                    assert text.endswith('; narrow the pattern, path or glob\n'), text
                    assert len(result) == 100 and '100 matches' in text, text
        write('names.md', ''.join('# ' + '漢😀' * 100 + f' {i}\n' for i in range(100)))
        values, text = capture(code.symbols, 'names.md')
        assert len(values) == 100 and len(text.encode()) <= code.LIMIT
        assert text.endswith('100 symbols (lexical)\n') and 'more symbols' in text, text
        "#);
}

#[test]
fn signature_delimiters_ignore_nested_array_semicolons_and_const_braces() {
    run(r#"
        write('arrays.rs', 'fn take(bytes: [u8; 32]) {\n    use_bytes(bytes);\n}\n'
              'fn nested(\n    callback: fn([u8; { 32 }]),\n) {\n    work();\n}\n'
              'type Callback = fn(\n    [u8; 32],\n);\n'
              'impl Record {\n    fn member(bytes: [u8; 32]) {\n        work();\n    }\n}\n')
        for at, start, end in [(2, 1, 3), (7, 4, 8), (10, 9, 11), (14, 13, 15)]:
            span, text = capture(code.block, 'arrays.rs', at)
            assert span is not None and (span.start, span.end) == (start, end), text
        values, text = capture(code.symbols, 'arrays.rs')
        assert [(s.name, s.span.start, s.span.end) for s in values] == [
            ('take', 1, 3), ('nested', 4, 8), ('Callback', 9, 11), ('Record', 12, 16)], text
        "#);
}

#[test]
fn toml_comments_and_quoted_hashes_do_not_change_multiline_string_state() {
    run(r###"
        import tomllib
        source = ('[one]\n# Example: """\n[two]\nvalue = "#inside"#"""\n'
                  '[three]\n  # Example: \'\'\'\n[four]\n'
                  'literal = \'"""\'\nbasic = "\'\'\'"\n'
                  'multi = """# not a comment\n[not_a_table]\n'
                  '\\""" still inside\n"""\n[five]\n'
                  'literal_multi = \'\'\'# also not a comment\n[also_not_a_table]\n\'\'\'\n'
                  '[six]\n')
        assert list(tomllib.loads(source)) == ['one', 'two', 'three', 'four', 'five', 'six']
        write('quotes.toml', source)
        values, text = capture(code.symbols, 'quotes.toml')
        assert [s.name for s in values] == ['one', 'two', 'three', 'four', 'five', 'six'], text
        rows = source.splitlines()
        starts = [rows.index(f'[{name}]') + 1 for name in ('one', 'two', 'three', 'four', 'five', 'six')]
        for index, start in enumerate(starts):
            span, text = capture(code.block, 'quotes.toml', start)
            expected_end = starts[index + 1] - 1 if index + 1 < len(starts) else len(rows)
            assert (span.start, span.end) == (start, expected_end), text
            assert (values[index].span.start, values[index].span.end) == (start, expected_end)
        "###);
}

#[test]
fn rust_nested_comments_mask_every_definition_and_brace_until_the_outer_end() {
    run(r###"
        write('comments.rs', '/* outer\n /* inner */\nfn phantom() {\n}\n*/\n'
              'fn real() {\n    /* outer /* inner */ } ; */\n'
              '    let text = "/* not a comment */";\n'
              '    let raw = r#"/* neither */"#;\n}\n'
              '/* unfinished /* inner */\nfn hidden() {}\n')
        values, text = capture(code.symbols, 'comments.rs')
        assert [(s.name, s.span.start, s.span.end) for s in values] == [('real', 6, 10)], text
        span, text = capture(code.block, 'comments.rs', 8)
        assert (span.start, span.end) == (6, 10), text
        for number in (3, 12):
            span, text = capture(code.block, 'comments.rs', number)
            assert span is None and 'no enclosing definition' in text, text
        "###);
}

#[test]
fn markdown_setext_headings_require_paragraph_text_outside_fences() {
    run(r#"
        source = ('# Real\n```text\ninside\n```\n---\n\n'
                  'Title\n=====\n\n~~~\ncode\n~~~ trailing text\n'
                  'still inside\n~~~\n---\n\n'
                  '    indented code\n---\n\n- list item\n---\n\n'
                  '# Last\n---\n')
        write('headings.md', source)
        values, text = capture(code.symbols, 'headings.md')
        assert [s.name for s in values] == ['Real', 'Title', 'Last'], text
        for number in (4, 5):
            span, text = capture(code.block, 'headings.md', number)
            assert (span.start, span.end) == (1, 6), text
        "#);
}

#[test]
fn search_backends_share_git_selection_including_tracked_ignored_files() {
    run(r#"
        git, rg = shutil.which('git'), shutil.which('rg')
        assert git
        shutil.rmtree('search/.git')
        subprocess.run([git, 'init', '-q', 'search'], check=True)
        write('search/tracked.txt', 'needle tracked\n')
        subprocess.run([git, '-C', 'search', 'add', 'tracked.txt'], check=True)
        write('search/.gitignore', 'tracked.txt\nuntracked.txt\n')
        write('search/untracked.txt', 'needle untracked\n')
        write('search/.ignore', 'rg-only.txt\n')
        write('search/.rgignore', 'rg-other.txt\n')
        write('search/rg-only.txt', 'needle rg-only\n')
        write('search/rg-other.txt', 'needle rg-other\n')
        pathlib.Path('only-git').mkdir()
        pathlib.Path('only-git/git').symlink_to(git)
        original = os.environ['PATH']
        results = []
        try:
            for env in [str(pathlib.Path('only-git').resolve())] + ([original] if rg else []):
                os.environ['PATH'] = env
                values, text = capture(code.grep, 'needle', 'search', glob='*.txt', context=1)
                found = [(v.path, v.line, v.text) for v in values]
                assert len(found) == 6, (found, text)
                assert any(v.path == 'search/tracked.txt' for v in values), text
                assert not any(v.path == 'search/untracked.txt' for v in values), text
                results.append(found)
                empty, text = capture(code.grep, 'needle', 'search', glob='*.missing')
                assert empty == [] and '0 matches' in text, text
        finally:
            os.environ['PATH'] = original
        assert all(found == results[0] for found in results)
        "#);
}

#[test]
fn kernel_unicode_views_fit_without_dropping_the_continuation_or_footer() {
    let mut kernel = Interpreter::start();
    let fixture = tempfile::NamedTempFile::new().expect("fixture");
    std::fs::write(
        fixture.path(),
        format!("{}\n", "漢😀".repeat(100)).repeat(100),
    )
    .expect("write");
    let source = format!(
        "import outrig\nspan = outrig.code.lines({:?})",
        fixture.path()
    );
    let result = kernel.exec(1, &source);
    assert_eq!(result["dropped"], 0, "{result}");
    let output = result["output"].as_str().expect("output");
    assert!(output.len() <= 12 * 1024, "{} bytes", output.len());
    let last = output
        .lines()
        .filter_map(|line| line.split_once(": ")?.0.parse::<usize>().ok())
        .next_back()
        .expect("numbered lines");
    assert!(
        output.contains(&format!("[cut at line {last}:")),
        "{output}"
    );
    assert_eq!(kernel.output(2, "span.end"), format!("{last}\n"));
    let source = format!("outrig.code.grep('漢', {:?})", fixture.path());
    let result = kernel.exec(3, &source);
    assert_eq!(result["dropped"], 0, "{result}");
    let output = result["output"].as_str().expect("output");
    assert!(output.contains("100 matches in 1 files ("), "{output}");
    assert!(
        output.contains("narrow the pattern, path or glob"),
        "{output}"
    );
}

#[test]
fn rg_uses_the_same_walk_binary_probe_and_bounded_file_batches_as_python() {
    run(r#"
        rg = shutil.which('rg')
        for i in range(140):
            write(f'walk/file {i}.txt', 'needle\n')
        for directory in ('target', 'node_modules', '__pycache__', '.venv', '.git'):
            write(f'walk/{directory}/skip.txt', 'needle\n')
        write('walk/.ignore', '*.txt\n')
        write('walk/.rgignore', '*.txt\n')
        write('walk/binary.txt', '\x00needle\n')
        write('walk/late-nul.txt', 'x' * 8200 + '\n\x00needle\n')
        pathlib.Path('only-rg').mkdir()
        if rg:
            pathlib.Path('only-rg/rg').symlink_to(rg)
        original = os.environ['PATH']
        results = []
        try:
            for env in ['', str(pathlib.Path('only-rg').resolve())]:
                os.environ['PATH'] = env
                values, text = capture(code.grep, 'needle', 'walk')
                found = [(v.path, v.line, v.text) for v in values]
                assert len(found) == 141, (len(found), text)
                results.append(found)
                values, text = capture(code.grep, 'needle', 'walk/binary.txt')
                assert values == [] and '0 matches' in text, text
        finally:
            os.environ['PATH'] = original
        assert results[0] == results[1]
        "#);
}

#[test]
fn rust_raw_byte_and_c_strings_hide_quotes_braces_and_phantom_definitions() {
    run(r#####"
        for prefix in ('r', 'br', 'cr'):
            for hashes in ('', '#', '###'):
                # Exercise exposed braces/definitions both with and without comment markers.
                for suffix in ('}', '} /*'):
                    interior = ('" ' if hashes else '') + suffix
                    source = ('fn real() {\n    let text = ' + prefix + hashes + '"' + interior + '\n'
                              'fn phantom() {}\n' + '"' + hashes + ';\n    work();\n}\n')
                    write('raw.rs', source)
                    values, text = capture(code.symbols, 'raw.rs')
                    assert [(s.name, s.span.start, s.span.end) for s in values] == [('real', 1, 6)], (prefix, hashes, text)
                    for number in (2, 3, 5, 6):
                        span, text = capture(code.block, 'raw.rs', number)
                        assert (span.start, span.end) == (1, 6), (prefix, hashes, text)
        "#####);
}

#[test]
fn search_anchors_agree_on_crlf_and_mixed_line_endings() {
    run(r#"
        pathlib.Path('crlf.txt').write_bytes(b'needle\r\nother\nNeedle\r\n\r\nneedle\r\n')
        cases = [('needle$', {}, [1, 5]), ('^needle$', {'ignore_case': True}, [1, 3, 5]),
                 ('^$', {}, [4]), ('other$', {}, [2]), ('needle$', {'fixed': True}, [])]
        for pattern, options, expected in cases:
            outputs = []
            for use_rg in available_backends():
                with search_backend(use_rg):
                    values, text = capture(code.grep, pattern, 'crlf.txt', context=1, **options)
                assert [m.line for m in values] == expected, (use_rg, pattern, text)
                assert all('\r' not in m.text for m in values), values
                outputs.append(text.replace('(python)', '(rg)'))
            assert all(text == outputs[0] for text in outputs), outputs
        "#);
}

#[test]
fn non_utf8_paths_keep_their_identity_and_render_with_backslashreplace() {
    run(r#"
        raw_path = b'file-\xff.rs'
        path = os.fsdecode(raw_path)
        source = 'fn example() {\n    // needle\n}\n'
        write(path, source)
        for call, args in ((code.lines, (path,)), (code.block, (path, 2))):
            span, text = capture(call, *args)
            assert span.text == source and os.fsencode(span.path) == raw_path
            assert '\\udcff' in text, repr(text)
            for limit in (1, 50, 125, 1000):
                span, text = capture(call, *args, limit=limit)
                assert len(text.encode('utf-8')) <= limit
        outputs = []
        for use_rg in available_backends():
            with search_backend(use_rg):
                values, text = capture(code.grep, 'needle', path)
                assert len(values) == 1 and os.fsencode(values[0].path) == raw_path, (values, text)
                assert code.Span(values[0].path, 2, 2).text == '    // needle\n'
                assert '\\udcff' in text, repr(text)
                outputs.append(text.replace('(python)', '(rg)'))
                values, text = capture(code.grep, 'needle', '.', glob='*.rs', limit=100)
                assert len(text.encode('utf-8')) <= 100
                assert any(os.fsencode(m.path) == raw_path for m in values)
        assert all(text == outputs[0] for text in outputs)
        "#);
}

#[test]
fn multiline_setext_headings_keep_the_whole_paragraph_and_selection() {
    run(r#"
        source = ('First line\nsecond line\n===\nbody\n\n'
                  'Next\npart\n---\nchild body\n# Last\nend\n')
        write('multiline.md', source)
        values, text = capture(code.symbols, 'multiline.md')
        assert [s.name for s in values] == ['First line second line', 'Next part', 'Last'], text
        assert [(s.span.start, s.span.end) for s in values] == [(1, 9), (6, 9), (10, 11)]
        assert [(s.selection.start, s.selection.end) for s in values] == [(1, 2), (6, 7), (10, 10)]
        assert [s.selection.text for s in values] == ['First line\nsecond line', 'Next\npart', 'Last']
        assert values[0].signature == 'First line\nsecond line'
        for number in (1, 2):
            span, text = capture(code.block, 'multiline.md', number)
            assert span is not None and (span.start, span.end) == (1, 9), text
        for number in (6, 7):
            span, text = capture(code.block, 'multiline.md', number)
            assert (span.start, span.end) == (6, 9), text
        write('indented.md', 'previous paragraph\n\n  First  \n second  \n---\n')
        values, text = capture(code.symbols, 'indented.md')
        assert [s.name for s in values] == ['First second'], text
        assert (values[0].span.start, values[0].span.end) == (3, 5)
        assert values[0].selection.text == 'First  \n second'
        "#);
}

#[test]
fn invalid_patterns_are_rejected_even_when_no_files_are_selected() {
    run(r#"
        import re
        pathlib.Path('empty').mkdir()
        write('populated/file.txt', 'needle\n')
        write('-', 'needle\n')
        for use_rg in available_backends():
            with search_backend(use_rg):
                for path, options in [('empty', {}), ('populated', {'glob': '*.missing'})]:
                    for pattern in ('(', '[', '*'):
                        try:
                            capture(code.grep, pattern, path, **options)
                        except (re.error, RuntimeError):
                            pass
                        else:
                            assert False, (use_rg, path, pattern)
                    for pattern, extra in [('(', {'fixed': True}), ('needle', {}), ('', {})]:
                        values, text = capture(code.grep, pattern, path, **options, **extra)
                        assert values == [] and '0 matches' in text, text
                values, text = capture(code.grep, 'needle', '-')
                assert len(values) == 1 and values[0].path == '-', text
                if use_rg:
                    # Validation must use rg's own syntax, not Python re's subset.
                    values, text = capture(code.grep, r'\p{L}', 'empty')
                    assert values == [] and '0 matches' in text
        "#);
}

#[test]
fn symbols_show_all_rows_when_the_rows_and_footer_fit_exactly() {
    run(r#"
        write('one.rs', 'fn a() {}\n')
        values, text = capture(code.symbols, 'one.rs', limit=30)
        assert text == '1: fn a\n1 symbols (lexical)\n', text
        for count in (1, 2, 3, 10):
            write('short.rs', ''.join(f'fn item_{i}() {{}}\n' for i in range(count)))
            _, full = capture(code.symbols, 'short.rs')
            values, text = capture(code.symbols, 'short.rs', limit=len(full.encode('utf-8')))
            assert len(values) == count and text == full, text
        write('unicode.md', '# 漢😀\n# 文本\n')
        _, full = capture(code.symbols, 'unicode.md')
        _, text = capture(code.symbols, 'unicode.md', limit=len(full.encode('utf-8')))
        assert text == full, text
        "#);
}

#[test]
fn kernel_code_views_render_non_utf8_filenames_without_losing_the_path() {
    let mut kernel = Interpreter::start();
    let directory = tempfile::tempdir().expect("directory");
    let source = format!(
        r#"import os, pathlib, outrig
path = os.path.join({:?}, os.fsdecode(b'file-\xff.rs'))
pathlib.Path(path).write_text('fn example() {{\n    // needle\n}}\n')
span = outrig.code.lines(path, limit=150)
"#,
        directory.path()
    );
    let result = kernel.exec(1, &source);
    assert_eq!(result["dropped"], 0, "{result}");
    let output = result["output"].as_str().expect("output");
    assert!(output.contains("file-\\udcff.rs"), "{output}");
    assert!(output.len() <= 150, "{output}");
    assert_eq!(kernel.output(2, "span.path == path"), "True\n");
    let output = kernel.output(
        3,
        "matches = outrig.code.grep('needle', path)\nprint(matches[0].path == path)",
    );
    assert!(
        output.contains("file-\\udcff.rs") && output.ends_with("True\n"),
        "{output}"
    );
}

#[test]
fn rust_const_generic_braces_are_not_definition_bodies() {
    run(r#"
        declarations = [
            'fn make() -> Array<{ 2 + 2 }> {',
            'fn nested() -> Outer<Inner<{ 2 + 2 }>> {',
            'fn qualified() -> <Array<{ 2 + 2 }> as Trait>::Output {',
            'fn callback<F: Fn() -> Array<{ 2 + 2 }>>() -> Array<{ 4 }> {',
            'fn compare() -> Array<{ if 1 < 2 { 4 } else { 8 } }> {',
            'fn shifted() -> Array<{ 1 << 2 }> {',
            'fn multiline() -> Outer<\n    Inner<{ 2 + 2 }>,\n> {',
        ]
        for declaration in declarations:
            source = declaration + '\n    work();\n}\n'
            write('generics.rs', source)
            end = len(source.splitlines())
            span, text = capture(code.block, 'generics.rs', end - 1)
            assert span is not None and (span.start, span.end) == (1, end), (declaration, text)
            values, text = capture(code.symbols, 'generics.rs')
            assert len(values) == 1 and (values[0].span.start, values[0].span.end) == (1, end), text
        for declaration, value in [('const SMALL: bool =', '1 < 2'),
                                   ('static SMALL: bool =', '1 < 2'),
                                   ('const SHIFT: usize =', '1 << 2'),
                                   ('const WIDTH: Array<{ 2 + 2 }> =', 'Array::new()')]:
            write('generics.rs', declaration + '\n    ' + value + ';\n')
            span, text = capture(code.block, 'generics.rs', 2)
            assert (span.start, span.end) == (1, 2), text
        write('generics.rs', 'type Alias =\n    Array<{ 2 + 2 }>;\n')
        span, text = capture(code.block, 'generics.rs', 2)
        assert (span.start, span.end) == (1, 2), text
        "#);
}

#[test]
fn invalid_utf8_files_use_the_same_replacement_text_for_both_search_backends() {
    run(r#"
        pathlib.Path('encoding').mkdir()
        contents = {
            'invalid.txt': b'caf\xe9\n',
            'late.txt': b'x' * 140000 + b'\ncaf\xff\r\n',
            'trailing.txt': b'caf\xe9',
            'valid.txt': b'cafz\n',
            'bom.txt': b'\xef\xbb\xbfcafz\n',
            'boundary.txt': b'x' * 8191 + '☃\n'.encode('utf-8'),
            'binary.txt': b'\xff\x00cafz\n',
        }
        for name, contents_ in contents.items():
            pathlib.Path('encoding', name).write_bytes(contents_)
        for pattern, options, expected in [('caf.', {}, 5), ('caf�', {'fixed': True}, 3),
                                           ('^caf.$', {}, 4), ('caf\\w', {}, 2)]:
            outputs = []
            for use_rg in available_backends():
                with search_backend(use_rg):
                    values, text = capture(code.grep, pattern, 'encoding', context=1, **options)
                found = [(m.path, m.line, m.text) for m in values]
                assert len(found) == expected, (use_rg, pattern, found, text)
                assert all('binary' not in m.path for m in values)
                assert '(rg+python)' in text if use_rg else '(python+walk)' in text, text
                outputs.append(found)
            assert all(found == outputs[0] for found in outputs)
        for use_rg in available_backends():
            with search_backend(use_rg):
                values, text = capture(code.grep, 'caf.', 'encoding/invalid.txt')
                assert [(m.line, m.text) for m in values] == [(1, 'caf�')], text
                values, text = capture(code.grep, '☃$', 'encoding/boundary.txt')
                assert len(values) == 1, text
                assert '(rg)' in text if use_rg else '(python)' in text, text
        "#);
}

#[test]
fn bytes_and_pathlike_continuations_reopen_the_original_file() {
    run(r#"
        import ast, re
        path = b"bytes-\xff-'name.rs"
        source = 'fn real() {\n' + '    work();\n' * 30 + '}\n'
        with open(path, 'w', encoding='utf-8') as stream:
            stream.write(source)
        class BytesPath:
            def __fspath__(self):
                return path
            def __str__(self):
                return 'not-the-file'
        for supplied in (path, BytesPath(), pathlib.Path(os.fsdecode(path))):
            span, text = capture(code.lines, supplied, limit=240)
            assert 0 < span.end < 32, text
            suggested = re.search(r'continue with (lines\(.*\))\]\n$', text)[1]
            expression = ast.parse(suggested, mode='eval').body
            assert isinstance(expression.func, ast.Name) and expression.func.id == 'lines'
            arguments = [ast.literal_eval(arg) for arg in expression.args]
            assert os.fsencode(arguments[0]) == path and arguments[1:] == [span.end + 1, 32]
            following, _ = capture(code.lines, *arguments)
            assert following.text == ''.join(source.splitlines(keepends=True)[span.end:])
            assert os.fsencode(following.path) == path
            span, text = capture(code.block, supplied, 2)
            assert span.start == 1 and span.end == 32, text
            values, text = capture(code.symbols, supplied)
            assert [s.name for s in values] == ['real'], text
            values, text = capture(code.grep, 'work', supplied)
            assert len(values) == 30 and all(os.fsencode(m.path) == path for m in values), text
        "#);
}

#[test]
fn displayed_filenames_cannot_inject_numbered_lines_or_terminal_controls() {
    run(r#"
        path = 'source\n98: forged\r\x1b[31m\u2028\u202e\\tail.rs'
        display = r'source\n98: forged\r\x1b[31m\u2028\u202e\\tail.rs'
        source = 'fn real() {\n    // needle\n}\n'
        write(path, source)
        for call, args in ((code.lines, (path,)), (code.lines, (path, 99)),
                           (code.block, (path, 2)), (code.block, (path, 99)),
                           (code.block, (path, 'absent'))):
            value, text = capture(call, *args)
            assert display in text, repr(text)
            assert all(c not in text for c in ('\r', '\x1b', '\u2028', '\u202e')), repr(text)
            assert not any(line.startswith('98:') for line in text.splitlines()), repr(text)
            if isinstance(value, code.Span):
                assert value.path == path
        for use_rg in available_backends():
            with search_backend(use_rg):
                values, text = capture(code.grep, 'needle', path)
                assert text.startswith(display + '\n2:'), repr(text)
                assert values[0].path == path and code.Span(values[0].path, 1, 3).text == source
        write(path, 'needle\n' * 200)
        values, text = capture(code.grep, 'needle', path, limit=200)
        assert len(values) == 200 and len(text.encode('utf-8')) <= 200, repr(text)
        assert display + ': 200\n' in text and 'narrow' in text, repr(text)
        for file in ('newline\n.rs', r'newline\n.rs'):
            write(file, 'value\n')
        _, escaped_newline = capture(code.lines, 'newline\n.rs')
        _, escaped_backslash = capture(code.lines, r'newline\n.rs')
        assert escaped_newline.splitlines()[0] != escaped_backslash.splitlines()[0]
        "#);
}

#[test]
fn kernel_search_headers_escape_filename_controls_but_return_the_real_path() {
    let mut kernel = Interpreter::start();
    let directory = tempfile::tempdir().expect("directory");
    let source = format!(
        r#"import os, pathlib, outrig
path = os.path.join({:?}, 'source\n98: forged\x1b[31m.rs')
pathlib.Path(path).write_text('needle\n')
matches = outrig.code.grep('needle', path)
assert matches[0].path == path
"#,
        directory.path()
    );
    let result = kernel.exec(1, &source);
    assert_eq!(result["dropped"], 0, "{result}");
    let output = result["output"].as_str().expect("output");
    assert!(
        output.contains(r"source\n98: forged\x1b[31m.rs"),
        "{output}"
    );
    assert!(!output.contains('\u{1b}'), "{output}");
    assert!(
        !output.lines().any(|line| line.starts_with("98:")),
        "{output}"
    );
}

#[test]
fn rust_const_and_static_initializers_end_at_the_outer_semicolon() {
    run(r#"
        expressions = [
            'if true {\n    let chosen = 1;\n    chosen\n} else {\n    2\n}',
            'match true {\n    true => { 1 },\n    false => { 2 },\n}',
            '{\n    let chosen = { 1 };\n    chosen\n}',
            'Holder {\n    value: { 1 },\n}\n.value',
        ]
        for keyword in ('const', 'static', 'static mut'):
            for expression in expressions:
                source = f'{keyword} VALUE: u32 = {expression}\n;\n'
                end = len(source.splitlines())
                write('initializers.rs', source + 'fn after() {}\n')
                values, text = capture(code.symbols, 'initializers.rs')
                assert [s.name for s in values] == ['VALUE', 'after'], text
                assert (values[0].span.start, values[0].span.end) == (1, end), text
                assert values[0].span.text == source
                for number in range(1, end + 1):
                    span, text = capture(code.block, 'initializers.rs', number)
                    assert span is not None and (span.start, span.end) == (1, end), (number, text)
        "#);
}

#[test]
fn impl_names_follow_the_balanced_leading_generic_group() {
    run(r#"
        headers = [
            'impl<T: Trait<Item = Vec<u8>>> Foo<T> {',
            'impl<T: Fn() -> Vec<u8>> Foo<T> {',
            'impl<T: Trait<Item = Foo<u8>>> Foo<T> {',
            'impl<T: Trait<Item = Array<{ if 1 < 2 { 4 } else { 8 } }>>> Foo<T> {',
            'impl<T: Trait<Item = Vec<u8>>>Foo<T> {',
            'impl<\n    T: Trait<Item = Vec<u8>>,\n>\n    Foo<T> {',
        ]
        for header in headers:
            source = header + '\n    fn method() {}\n}\n'
            write('impl.rs', source)
            rows = source.splitlines()
            expected_row = next(i for i, row in enumerate(rows, 1) if 'Foo<T> {' in row)
            expected_col = rows[expected_row - 1].rindex('Foo<T> {') + 1
            values, text = capture(code.symbols, 'impl.rs')
            assert len(values) == 1 and values[0].name == 'Foo', text
            symbol = values[0]
            assert symbol.kind == 'impl'
            assert (symbol.span.start, symbol.span.end) == (1, len(rows)), text
            assert (symbol.selection.start, symbol.selection.col) == (expected_row, expected_col), text
            assert symbol.selection.text == 'Foo'
            for number in (1, expected_row, len(rows)):
                span, text = capture(code.block, 'impl.rs', number)
                assert (span.start, span.end) == (1, len(rows)), text
        "#);
}

#[test]
fn static_names_skip_only_the_optional_mut_keyword() {
    run(r#"
        declarations = [
            ('static mut COUNTER: usize = 0;', 'COUNTER'),
            ('pub static mut COUNTER: usize = 0;', 'COUNTER'),
            ('static /* declaration */ mut /* qualifier */ COUNTER: usize = 0;', 'COUNTER'),
            ('pub static\n    mut\n    COUNTER: usize =\n    0;', 'COUNTER'),
            ('static mut_count: usize = 0;', 'mut_count'),
            ('static mut\u0301: usize = 0;', 'mut\u0301'),
            ('static r#mut: usize = 0;', 'r#mut'),
        ]
        for declaration, name in declarations:
            source = declaration + '\n'
            write('statics.rs', source)
            values, text = capture(code.symbols, 'statics.rs')
            assert len(values) == 1 and values[0].name == name, text
            symbol = values[0]
            assert symbol.kind == 'static' and symbol.selection.text == name, text
            assert symbol.span.text == source, text
            rows = source.splitlines()
            expected_row = next(i for i, row in enumerate(rows, 1) if name + ':' in row)
            expected_col = rows[expected_row - 1].index(name + ':') + 1
            assert (symbol.selection.start, symbol.selection.col) == (expected_row, expected_col)
            span, text = capture(code.block, 'statics.rs', len(rows))
            assert (span.start, span.end) == (1, len(rows)), text
        "#);
}

#[test]
fn impl_symbols_select_the_implementing_type_not_the_trait_or_namespace() {
    run(r#"
        cases = [
            ('impl Drop for Owned {', 'Owned', 'Owned'),
            ('impl fmt::Display for Widget {', 'Widget', 'Widget'),
            ('unsafe impl ::core::marker::Send for Widget {', 'Widget', 'Widget'),
            ('unsafe impl::core::marker::Send for Widget {', 'Widget', 'Widget'),
            ('impl<T> ::traits::Display<T> for crate::types::Widget<T> {', 'Widget<T>', 'Widget'),
            ('impl<T> Trait<for<\'a> fn(&\'a T)> for Widget<T> {', 'Widget<T>', 'Widget'),
            ('impl Trait<Widget> for Widget<Other<Widget>> {', 'Widget<Other<Widget>>', 'Widget'),
            ('impl ::traits::r#for for ::types::Widget {', 'Widget', 'Widget'),
            ('impl ::traits::r#where for ::types::r#for {', 'r#for {', 'r#for'),
            ('impl ::types::Owned {', 'Owned', 'Owned'),
            ('impl Drop for::types::Owned {', 'Owned', 'Owned'),
            ('impl crate::Owned<T> where T: for<\'a> Bound<\'a> {', 'Owned<T>', 'Owned'),
            ('impl<T> Trait<T> for\n    crate::types::Widget<T>\nwhere\n    T: Bound,\n{', 'Widget<T>', 'Widget'),
            ('impl Trait for <Concrete as Other>::Item {', 'Item {', 'Item'),
        ]
        for header, target_token, name in cases:
            source = header + '\n    fn method() { for _ in 0..1 {} }\n}\n'
            write('targets.rs', source)
            values, text = capture(code.symbols, 'targets.rs')
            assert len(values) == 1 and values[0].name == name, (header, text)
            symbol = values[0]
            offset = header.rindex(target_token)
            expected_row = header.count('\n', 0, offset) + 1
            expected_col = offset - header.rfind('\n', 0, offset)
            assert symbol.kind == 'impl' and symbol.selection.text == name, (header, symbol.selection)
            assert (symbol.selection.start, symbol.selection.col) == (expected_row, expected_col), header
            assert (symbol.span.start, symbol.span.end) == (1, len(source.splitlines()))
            for line in (1, expected_row, len(source.splitlines())):
                span, text = capture(code.block, 'targets.rs', line)
                assert span is not None and span.text == source, (header, line, text)
        "#);
}

#[test]
fn non_path_impl_targets_keep_their_type_selection_and_header_block() {
    run(r#"
        cases = [
            ('impl<\'a, T> Trait for ', '&\'a mut Widget<T>'),
            ('impl Trait for ', '*const Widget'),
            ('impl Trait for ', '[Widget; 4]'),
            ('impl Trait for ', '(Widget, Other)'),
            ('impl Trait for ', '[\n    Widget;\n    4\n]'),
            ('impl Trait for ', 'for<\'a> fn(&\'a Widget) -> usize'),
        ]
        for prefix, target in cases:
            source = prefix + target + ' {\n}\n'
            write('other_targets.rs', source)
            values, text = capture(code.symbols, 'other_targets.rs')
            assert len(values) == 1, (target, text)
            symbol = values[0]
            assert symbol.name == ' '.join(line.strip() for line in target.splitlines()), text
            assert symbol.selection.text == target, (target, symbol.selection.text)
            assert symbol.span.text == source
            span, text = capture(code.block, 'other_targets.rs', 1)
            assert span is not None and span.text == source, (target, text)
        "#);
}

#[test]
fn rust_inline_attributes_and_split_qualifiers_preserve_item_locations() {
    run(r#"
        first = '#[doc = concat!(stringify!([x]), "]")] #[inline] fn f() {}'
        header = 'unsafe\n    impl Send for Widget {'
        write('prefix.rs', first + '\n/// Marker.\n' + header + '\n}\n'
              'pub(crate) const\nunsafe\nfn g() {}\nconst\nN: usize = 1;\n')
        values, text = capture(code.symbols, 'prefix.rs')
        assert [s.name for s in values] == ['f', 'Widget', 'g', 'N'], text
        assert [s.selection.text for s in values] == ['f', 'Widget', 'g', 'N']
        assert [(s.span.start, s.span.end) for s in values] == [(1, 1), (2, 5), (6, 8), (9, 10)]
        assert [s.signature for s in values[:3]] == [first, header, 'pub(crate) const\nunsafe\nfn g() {}']
        for number, symbol in [(1, values[0]), (3, values[1]), (7, values[2])]:
            span, text = capture(code.block, 'prefix.rs', number)
            assert span.text == symbol.span.text, text
        "#);
}
