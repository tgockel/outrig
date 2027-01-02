"""Bounded, line-numbered source reading: lines, grep, block, symbols.

Each helper prints (at most limit UTF-8 bytes, including newlines) and returns locations,
not its rendering. Lines are 1-based and inclusive; columns, when set, are 1-based too.
Source lines over 500 characters are clipped. Returned lists have a one-line count repr;
index or iterate them for the values. Span.text reads the file lazily, without clipping.
Paths accept strings, bytes, and path-like objects. Displayed filenames escape nonprintable
characters and backslashes; returned paths still open the original files.

Search uses rg when installed, otherwise git's file list or a Python walk. The footer
names the backend. Use regex syntax common to rg and Python re, or fixed=True for literal
text. Both backends search the same files: git's tracked and unignored files in a
repository, otherwise a walk skipping common build/dependency directories. Hidden files
are included; tracked files stay searchable even if later ignored. Ripgrep's .ignore and
.rgignore files do not change this selection. A glob filters paths (e.g. '*.rs'); both
backends skip files with a NUL in the first 8 KiB. Invalid UTF-8 uses replacement characters
for matching too: even with rg installed, those files use Python (footer: rg+python).

Blocks and symbols are lexical navigation, not a parser: braces for brace languages,
indentation otherwise, Markdown headings and TOML tables. Symbols lists top-level items
(all Markdown headings). Span, Match and Symbol are plain location records; help each
class for its constructor. Missing matches print a notice; missing paths raise as open does.
"""

import base64 as _base64
import codecs as _codecs
import fnmatch as _fnmatch
import json as _json
import os as _os
from pathlib import Path as _Path
import re as _re
import shutil as _shutil
import subprocess as _subprocess
import io as _io
import tokenize as _tokenize

__all__ = ['LIMIT', 'Span', 'Match', 'Symbol', 'lines', 'grep', 'block', 'symbols']
LIMIT = 12 * 1024


class Span:
    """A file region, inclusive lines; optional columns select within its end lines."""

    def __init__(self, path, start, end, col=None, end_col=None):
        self.path = _os.fspath(path)
        self.start, self.end = start, end
        self.col, self.end_col = col, end_col

    @property
    def text(self):
        """Read the current file region, not a cached or clipped rendering."""
        with open(self.path, encoding='utf-8', errors='replace', newline='\n') as source:
            rows = source.readlines()[self.start - 1:self.end]
        if rows and self.end_col is not None:
            rows[-1] = rows[-1][:self.end_col]
        if rows and self.col is not None:
            rows[0] = rows[0][self.col - 1:]
        return ''.join(rows)

    def __repr__(self):
        return f'Span({_clip(repr(self.path), 160)}, {self.start}, {self.end})'


class Match:
    """One matching line, with its unabridged text (without the line ending)."""

    def __init__(self, path, line, text):
        self.path, self.line, self.text = _os.fspath(path), line, text

    def __repr__(self):
        return f'Match({_clip(repr(self.path), 160)}, {self.line}, {_clip(repr(self.text), 120)})'


class Symbol:
    """A definition: full span, name selection, optional parent, signature and backend."""

    def __init__(self, name, kind, span, selection, parent=None, signature=None, backend='lexical'):
        self.name, self.kind, self.span = name, kind, span
        self.selection, self.parent = selection, parent
        self.signature, self.backend = signature, backend

    def __repr__(self):
        return f'Symbol({_clip(repr(self.name), 120)}, {self.kind!r}, {self.span!r})'


class _Results(list):
    def __init__(self, values, kind):
        super().__init__(values)
        self.kind = kind

    def __repr__(self):
        return f'<{len(self)} {self.kind}; index or iterate for locations>'


def _clip(text, width=500):
    if len(text) <= width:
        return text
    return text[:width] + f'[+{len(text) - width} chars]'


def _check_limit(limit):
    if not isinstance(limit, int) or limit < 1:
        raise ValueError('limit must be a positive integer')


def _display_path(path):
    # Keep metadata on one line and inert in a terminal. Escape backslashes too,
    # so a literal "\\n" cannot be confused with an escaped newline in a name.
    return ''.join(char if char.isprintable() and char != '\\' else repr(char)[1:-1]
                   for char in _os.fsdecode(path))


def _encoded(text):
    # Match the kernel's stdout policy, including surrogate-escaped Unix paths.
    return text.encode('utf-8', 'backslashreplace')


def _size(text):
    return len(_encoded(text))


def _print(text, limit):
    # Even a notice or a filename can exceed the budget. Tiny budgets cannot fit
    # a full continuation; never exceed them just to explain that fact.
    print(_encoded(text + '\n')[:limit].decode('utf-8', 'ignore'), end='')


def _rows(text):
    rows = text.split('\n')
    if rows[-1] == '':
        rows.pop()
    return [row.removesuffix('\r') for row in rows]


def _read(path):
    with open(path, encoding='utf-8', errors='replace', newline='') as source:
        return _rows(source.read())


def _window(path, rows, start, end, limit):
    total = len(rows)
    if start > total:
        _print(f'{_display_path(path)}: {total} lines; start {start} is out of range', limit)
        return Span(path, start, start - 1)
    end = min(end, total)
    header = f'{_display_path(path)}:{start}-{end} of {total} lines\n'
    path_expression = repr(_os.fspath(path))
    rendered = header
    size = _size(header)
    last = start - 1
    for number in range(start, end + 1):
        row = f'{number}: {_clip(rows[number - 1])}\n'
        continuation = (f'[cut at line {number}: continue with '
                        f'lines({path_expression}, {number + 1}, {end})]\n')
        reserve = _size(continuation) if number < end else 0
        if size + _size(row) + reserve > limit:
            break
        rendered += row
        size += _size(row)
        last = number
    if last < end:
        rendered += f'[cut at line {last}: continue with lines({path_expression}, {last + 1}, {end})]\n'
    _print(rendered.removesuffix('\n'), limit)
    return Span(path, start, last)


def lines(path, start=1, end=None, *, limit=LIMIT) -> Span:
    """Print an inclusive range (default: through EOF); return the displayed span.

    A cut names the next start. Out-of-range starts report the file length and return
    an empty span. Positive limits smaller than the header/notice clip even that text.
    """
    _check_limit(limit)
    if start < 1 or (end is not None and end < start):
        raise ValueError('expected 1 <= start <= end')
    path = _os.fspath(path)
    rows = _read(path)
    return _window(path, rows, start, len(rows) if end is None else end, limit)


def _glob_matches(path, glob):
    if glob is None:
        return True
    exclude = glob.startswith('!')
    pattern = glob[1:] if exclude else glob
    name = path if '/' in pattern else _os.path.basename(path)
    matches = _fnmatch.fnmatchcase(name, pattern) or (
        pattern.startswith('**/') and _fnmatch.fnmatchcase(name, pattern[3:]))
    return not matches if exclude else matches


def _files(path, glob):
    if _os.path.isfile(path):
        files = [str(_Path(path))] if _glob_matches(_os.path.basename(path), glob) else []
        return files, 'python'
    git = _shutil.which('git')
    if git:
        result = _subprocess.run(
            [git, '-C', path, 'ls-files', '-z', '--cached', '--others', '--exclude-standard'],
            capture_output=True)
        if result.returncode == 0:
            names = {_os.fsdecode(name) for name in result.stdout.split(b'\0') if name}
            return [str(_Path(path) / name) for name in sorted(names)
                    if _glob_matches(name, glob)
                    and not _Path(path, name).is_symlink()
                    and _Path(path, name).is_file()], 'python+git'
    skipped = {'.git', 'target', 'node_modules', '__pycache__', '.venv'}
    found = []
    for root, dirs, names in _os.walk(path):
        dirs[:] = sorted(d for d in dirs if d not in skipped and not _Path(root, d).is_symlink())
        for name in sorted(names):
            item = _Path(root, name)
            if (item.is_file() and not item.is_symlink()
                    and _glob_matches(str(item.relative_to(path)), glob)):
                found.append(str(item))
    return found, 'python+walk'


def _valid_utf8(source, head):
    """Validate across chunks without retaining another file-sized copy."""
    decoder = _codecs.getincrementaldecoder('utf-8')()
    try:
        decoder.decode(head)
        for chunk in iter(lambda: source.read(64 * 1024), b''):
            decoder.decode(chunk)
        decoder.decode(b'', final=True)
    except UnicodeDecodeError:
        return False
    return True


def _text_files(files, *, check_utf8=False):
    for file in files:
        with open(file, 'rb') as source:
            head = source.read(8192)
            if b'\0' in head:
                continue
            valid = not check_utf8 or _valid_utf8(source, head)
        yield file, valid


def _python_grep(pattern, files, before, after, ignore_case, fixed):
    regex = _re.compile(_re.escape(pattern) if fixed else pattern, _re.I if ignore_case else 0)
    matches, visible = [], {}
    for file in files:
        rows = _read(file)
        hits = [i for i, row in enumerate(rows) if regex.search(row)]
        if not hits:
            continue
        matches.extend(Match(file, i + 1, rows[i]) for i in hits)
        shown = {}
        for hit in hits:
            for i in range(max(0, hit - before), min(len(rows), hit + after + 1)):
                shown[i + 1] = rows[i]
        visible[file] = shown
    return matches, visible


def _json_text(value):
    if 'text' in value:
        return value['text']
    return _base64.b64decode(value['bytes']).decode('utf-8', 'replace')


def _json_path(value):
    if 'text' in value:
        return value['text']
    # JSON byte paths are filesystem names, not lossy-decoded source text.
    return _os.fsdecode(_base64.b64decode(value['bytes']))


def _file_batches(files):
    # Explicit paths keep rg from applying its own ignore policy. Bound argv
    # bytes as well as file count so a large tree does not hit ARG_MAX.
    batch, size = [], 0
    for file in files:
        cost = len(_os.fsencode(file)) + 1
        if batch and (size + cost > 32 * 1024 or len(batch) == 128):
            yield batch
            batch, size = [], 0
        batch.append(file)
        size += cost
    if batch:
        yield batch


def _rg_grep(rg, pattern, files, before, after, ignore_case, fixed):
    args = [rg, '--no-config', '--no-ignore', '--text', '--encoding', 'none',
            '--crlf', '--json', '-n', '--hidden',
            '-B', str(before), '-A', str(after)]
    if ignore_case:
        args.append('-i')
    if fixed:
        args.append('-F')
    matches, visible = [], {}
    # An empty stdin still makes rg validate its own pattern syntax when the
    # selection is empty. Never search the cwd or wait on the caller's stdin.
    for batch in (_file_batches(files) if files else ([],)):
        paths = ['./-' if file == '-' else file for file in batch] or ['-']
        result = _subprocess.run(args + ['--', pattern, *paths], input=b'', capture_output=True)
        if result.returncode not in (0, 1):
            raise RuntimeError(result.stderr.decode('utf-8', 'replace').strip())
        for event in result.stdout.splitlines():
            event = _json.loads(event)
            if event['type'] not in ('match', 'context'):
                continue
            data = event['data']
            file = str(_Path(_json_path(data['path'])))
            number = data['line_number']
            text = _json_text(data['lines']).removesuffix('\n').removesuffix('\r')
            visible.setdefault(file, {})[number] = text
            if event['type'] == 'match':
                matches.append(Match(file, number, text))
    return matches, visible


def grep(pattern, path='.', *, context=0, before=None, after=None,
         ignore_case=False, fixed=False, glob=None, limit=LIMIT) -> list[Match]:
    """Search a file/tree. Print matches plus context, or per-file counts if too large.

    before/after override context on that side. No match returns an empty list.
    All matches are returned, even when only a bounded count summary is printed.
    """
    _check_limit(limit)
    before = context if before is None else before
    after = context if after is None else after
    if any(not isinstance(n, int) or n < 0 for n in (context, before, after)):
        raise ValueError('context, before and after must be nonnegative integers')
    path = _os.fsdecode(path)
    _os.stat(path)  # A missing root must not become an empty walk or an rg error.
    rg = _shutil.which('rg')
    candidates, backend = _files(path, glob)
    files, replacement_files = [], []
    for file, valid in _text_files(candidates, check_utf8=bool(rg)):
        (files if valid else replacement_files).append(file)
    arguments = (pattern, files, before, after, ignore_case, fixed)
    matches, visible = _rg_grep(rg, *arguments) if rg else _python_grep(*arguments)
    if rg:
        backend = 'rg'
        if replacement_files:
            extra, context_lines = _python_grep(
                pattern, replacement_files, before, after, ignore_case, fixed)
            matches.extend(extra)
            visible.update(context_lines)
            backend = 'rg+python'
    matches.sort(key=lambda match: (match.path, match.line))
    counts, hit_lines = {}, set()
    for match in matches:
        counts[match.path] = counts.get(match.path, 0) + 1
        hit_lines.add((match.path, match.line))
    footer = f'{len(matches)} matches in {len(counts)} files ({backend})'
    rendered = []
    size = _size(footer) + 1
    for file in sorted(visible):
        rendered.append(f'{_display_path(file)}\n')
        size += _size(rendered[-1])
        previous = None
        for number, text in sorted(visible[file].items()):
            if previous is not None and number > previous + 1:
                rendered.append('--\n')
                size += 3
            marker = ':' if (file, number) in hit_lines else '-'
            row = f'{number}{marker}{_clip(text)}\n'
            rendered.append(row)
            size += _size(row)
            previous = number
            if size > limit:
                break
        if size > limit:
            break
    if size <= limit:
        _print(''.join(rendered) + footer, limit)
    else:
        footer += '; narrow the pattern, path or glob'
        summary = []
        size = _size(footer) + 1
        for file, count in counts.items():
            row = f'{_display_path(file)}: {count}\n'
            omitted = f'... {len(counts) - len(summary) - 1} more files\n'
            if size + _size(row) + _size(omitted) > limit:
                break
            summary.append(row)
            size += _size(row)
        if len(summary) < len(counts):
            summary.append(f'... {len(counts) - len(summary)} more files\n')
        _print(''.join(summary) + footer, limit)
    return _Results(matches, 'matches')


_RUST_VIS = r'pub(?:\([^)]*\))?'
_RUST_QUAL = r'(?:async|unsafe|default|const|extern)'  # ABI strings are already masked.
_RUST_PREFIX = _re.compile(rf'(?:{_RUST_VIS}|{_RUST_QUAL})(?:\s+{_RUST_QUAL})*')
_RUST = _re.compile(
    rf'^(?:{_RUST_VIS}\s+)?(?:{_RUST_QUAL}\s+)*'
    r'(?P<kind>fn|struct|enum|union|trait|impl|mod|type|const|static|macro_rules!)'
    r'(?=\s|<|::|$)')
_RUST_NAME = _re.compile(r'[^\s({:;<>=]+')
_PYTHON = _re.compile(r'^(?:async\s+)?(?P<kind>def|class)\s+(?P<name>\w+)')
_BRACES = {'.rs', '.c', '.h', '.cc', '.cpp', '.hpp', '.java', '.js', '.jsx',
           '.ts', '.tsx', '.go', '.cs', '.swift'}
# Mask strings and comments without moving a line or column. Single quotes only
# mask character literals, not Rust lifetimes. This remains a lexical heuristic.
_STRINGS = (r'\b[bc]?r(?P<hashes>\#*)".*?"(?P=hashes)|'
            r'"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\\n])\'')
_TOKENS = _re.compile(r'//[^\n]*|/\*.*?\*/|' + _STRINGS, _re.S)
_RUST_TOKENS = _re.compile(r'//[^\n]*|/\*|' + _STRINGS, _re.S)
_COMMENT_DELIMITERS = _re.compile(r'/\*|\*/')
_QUOTED = _re.compile(_TOKENS.pattern + r"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`", _re.S)


def _blank(text):
    return _re.sub(r'[^\n]', ' ', text)


def _masked(rows, rust=False):
    text = '\n'.join(rows)
    if not rust:
        return _QUOTED.sub(lambda m: _blank(m.group()), text).split('\n')
    rendered, cursor = [], 0
    while token := _RUST_TOKENS.search(text, cursor):
        end = token.end()
        if token.group() == '/*':
            depth = 1
            end = len(text)  # An unfinished outer comment still hides its contents.
            for delimiter in _COMMENT_DELIMITERS.finditer(text, token.end()):
                depth += 1 if delimiter.group() == '/*' else -1
                if depth == 0:
                    end = delimiter.end()
                    break
        rendered.extend((text[cursor:token.start()], _blank(text[token.start():end])))
        cursor = end
    rendered.append(text[cursor:])
    return ''.join(rendered).split('\n')


def _python_masked(rows):
    masked, continued = list(rows), set()
    try:
        tokens = _tokenize.generate_tokens(_io.StringIO('\n'.join(rows)).readline)
        for token in tokens:
            if token.type not in (_tokenize.STRING, _tokenize.COMMENT):
                continue
            (start, col), (end, end_col) = token.start, token.end
            continued.update(range(start, end))
            for row in range(start - 1, end):
                left = col if row == start - 1 else 0
                right = end_col if row == end - 1 else len(masked[row])
                masked[row] = masked[row][:left] + ' ' * (right - left) + masked[row][right:]
    except (_tokenize.TokenError, IndentationError):
        pass  # Still useful while the agent is in the middle of an edit.
    return masked, continued


def _attached(rows, start, floor=0):
    """Include immediately preceding comments, attributes and decorators."""
    indent = len(rows[start]) - len(rows[start].lstrip())
    while start > floor:
        previous = start - 1
        text = rows[previous].strip()
        if text.startswith(('///', '//!', '#[', '@', '# ')):
            start = previous
        elif text.endswith((']', ')', '*/')):
            # Multiline attribute, decorator or doc comment. Stop at a peer
            # statement rather than borrowing a previous definition's tail.
            while previous >= floor:
                line = rows[previous]
                stripped = line.strip()
                if stripped.startswith(('#[', '@', '/**', '/*!')):
                    start = previous
                    break
                if stripped and len(line) - len(line.lstrip()) <= indent and previous != start - 1:
                    break
                previous -= 1
            else:
                break
            if start != previous:
                break
        else:
            break
    return start


def _brace_ends(masked):
    stack, ends = [], {}
    for row, text in enumerate(masked):
        for col, char in enumerate(text):
            if char == '{':
                stack.append((row, col))
            elif char == '}' and stack:
                ends[stack.pop()] = row
    return ends


def _nesting(text):
    return text.count('(') + text.count('[') - text.count(')') - text.count(']')


def _signature_group(stack, char, previous, *, angles=False):
    # Existing (), [] and {} already protect their contents; comparisons and
    # shifts inside them are not type-argument delimiters. Nor is an arrow's >.
    if angles and all(group == '<' for group in stack):
        if char == '<':
            stack.append('<')
            return
        if char == '>' and stack and previous != '-':
            stack.pop()
            return
    if char in '([{':
        stack.append(char)
    elif char in ')]}' and stack and stack[-1] == {')': '(', ']': '[', '}': '{'}[char]:
        stack.pop()


def _next_nonspace(masked, row, col):
    while row < len(masked):
        while col < len(masked[row]) and masked[row][col].isspace():
            col += 1
        if col < len(masked[row]):
            return row, col
        row, col = row + 1, 0
    return None


def _leading_generic_end(masked, row, col):
    stack = []
    for number in range(row, len(masked)):
        for column in range(col if number == row else 0, len(masked[number])):
            text = masked[number]
            previous = text[column - 1] if column else ''
            _signature_group(stack, text[column], previous, angles=True)
            if not stack:
                return number, column + 1
    return None


def _rust_keyword(text, col, word):
    if not text.startswith(word, col):
        return False
    before = text[col - 1] if col else ''
    end = col + len(word)
    after = text[end] if end < len(text) else ''
    # Raw identifiers and Unicode identifier continuations are not keywords.
    return (before != '#' and not (before and ('_' + before).isidentifier())
            and not (after and ('_' + after).isidentifier()))


def _impl_target(masked, start):
    """Locate the target type, stopping before a where clause or the item body."""
    target, stack = start, []
    first_row, first_col = start
    for row in range(first_row, len(masked)):
        text = masked[row]
        for col in range(first_col if row == first_row else 0, len(text)):
            char = text[col]
            if not stack:
                if char in '{;' or _rust_keyword(text, col, 'where'):
                    return target, (row, col)
                if _rust_keyword(text, col, 'for'):
                    following = _next_nonspace(masked, row, col + 3)
                    binder = False
                    if following and masked[following[0]][following[1]] == '<':
                        inside = _next_nonspace(masked, following[0], following[1] + 1)
                        binder = inside is not None and masked[inside[0]][inside[1]] in "'>"
                    if not binder:
                        target = following
            _signature_group(stack, char, text[col - 1] if col else '', angles=True)
    return None


def _impl_path_name(path, masked, start, end):
    """Select a path's last component, not a namespace or a generic argument."""
    selected, position = None, start
    while position is not None and position < end:
        row, col = position
        text = masked[row]
        if text.startswith('::', col):
            position = _next_nonspace(masked, row, col + 2)
            continue
        if text[col] == '<':
            after = _leading_generic_end(masked, row, col)
            if after is None or after > end:
                return None
            position = _next_nonspace(masked, *after)
            if position is None or position >= end:
                return selected
            if not masked[position[0]].startswith('::', position[1]):
                return None
            continue
        name = _RUST_NAME.match(text, col)
        if name is None or not name[0].removeprefix('r#').isidentifier():
            return None
        selected = name[0], Span(path, row + 1, row + 1, col + 1, name.end())
        position = _next_nonspace(masked, row, name.end())
        if position is None or position >= end:
            return selected
        if (masked[position[0]][position[1]] != '<'
                and not masked[position[0]].startswith('::', position[1])):
            return None
    return selected


def _impl_name(path, rows, masked, start):
    region = _impl_target(masked, start)
    if region is None:
        return None
    target, end = region
    if target is None or target >= end:
        return None
    selected = _impl_path_name(path, masked, target, end)
    if selected is not None:
        return selected
    # References, arrays, tuples, function pointers, etc. have no nominal path
    # name. Keep the complete type spelling and its possibly multiline selection.
    row, col = end
    while (row, col) > target:
        if col == 0:
            row -= 1
            col = len(masked[row])
        elif masked[row][col - 1].isspace():
            col -= 1
        else:
            break
    if (row, col) <= target:
        return None
    first_row, first_col = target
    parts = rows[first_row:row + 1]
    parts[-1] = parts[-1][:col]
    parts[0] = parts[0][first_col:]
    name = ' '.join(part.strip() for part in parts)
    return name, Span(path, first_row + 1, row + 1, first_col + 1, col)


def _mask_rust_attributes(text):
    """Blank complete leading outer attributes without shifting the item or its name."""
    stripped = text.lstrip()
    if not stripped.startswith('#['):
        return text
    col = len(text) - len(stripped)
    while text.startswith('#[', col):
        depth = 1
        for end in range(col + 2, len(text)):
            depth += (text[end] == '[') - (text[end] == ']')
            if not depth:
                col = end + 1
                while col < len(text) and text[col].isspace():
                    col += 1
                break
        else:
            break
    return ' ' * col + text[col:]


def _rust_header_rows(masked):
    """Group qualifier-only lines with the following item, not with a const's name."""
    row = 0
    while row < len(masked):
        start = row
        while row + 1 < len(masked) and _RUST_PREFIX.fullmatch(masked[row].strip()):
            following = masked[row + 1].strip()
            if not (_RUST.match(following) or _RUST_PREFIX.fullmatch(following)):
                break
            row += 1
        yield start, row
        row += 1


def _rust_declaration(path, rows, masked, row):
    """Find an item name, or an impl target type, with its source selection."""
    text = masked[row]
    stripped = text.lstrip()
    declaration = _RUST.match(stripped)
    if declaration is None:
        return None
    kind = declaration['kind']
    position = _next_nonspace(masked, row, len(text) - len(stripped) + declaration.end())
    if (position is not None and kind == 'impl'
            and masked[position[0]][position[1]] == '<'):
        position = _leading_generic_end(masked, *position)
        if position is not None:
            position = _next_nonspace(masked, *position)
    if position is None:
        return None
    if kind == 'impl':
        selected = _impl_name(path, rows, masked, position)
        return (kind, *selected) if selected is not None else None
    row, col = position
    if kind == 'static':
        qualifier = _re.match(r'mut(?=\s|$)', masked[row][col:])
        if qualifier:
            position = _next_nonspace(masked, row, col + qualifier.end())
            if position is None:
                return None
            row, col = position
    name = _RUST_NAME.match(masked[row], col)
    return (kind, name[0], Span(path, row + 1, row + 1, col + 1, name.end())) if name else None


def _definition_end(masked, start, ends, rust_kind=None):
    """Find a body/terminator outside signature groups and Rust type arguments."""
    stack = []
    initializer = False
    for row in range(start, len(masked)):
        for col, char in enumerate(masked[row]):
            if not stack:
                if char == '=' and rust_kind in ('const', 'static'):
                    initializer = True
                if char == '{' and not initializer:
                    return ends.get((row, col), row)
                if char == ';':
                    return row
            # An initializer's braces are expression groups, not the item's end.
            previous = masked[row][col - 1] if col else ''
            _signature_group(stack, char, previous, angles=bool(rust_kind) and not initializer)
    return start


def _toml_quote(text, quote):
    """Carry only multiline-string state between lines; comments never open it."""
    i = 0
    while i < len(text):
        char = text[i]
        if quote is not None:
            if quote[0] == '"' and char == '\\':
                i += 2
                continue
            if text.startswith(quote, i):
                i += len(quote)
                if len(quote) == 3:
                    # TOML allows one or two extra quotes before the closing triple.
                    while i < len(text) and text[i] == quote[0]:
                        i += 1
                quote = None
                continue
        elif char == '#':
            break
        elif char in ('"', "'"):
            quote = char * 3 if text.startswith(char * 3, i) else char
            i += len(quote)
            continue
        i += 1
    return quote if quote is not None and len(quote) == 3 else None


def _paragraph_line(text):
    """A possible setext title, not a fence, heading, list, or other block marker."""
    if not text.strip() or text.startswith(('    ', '\t')):
        return False
    stripped = text.lstrip()
    if _re.match(r'(?:>|<|[-+*](?:\s|$)|#{1,6}(?:\s|$)|\d+[.)](?:\s|$))', stripped):
        return False
    return not _re.fullmatch(r'(?:(?:-\s*){3,}|(?:\*\s*){3,}|(?:_\s*){3,}|=+)', stripped)


def _definitions(path, rows, *, top_level=False):
    extension = _Path(_os.fsdecode(path)).suffix.lower()
    found = []
    if extension in ('.md', '.markdown'):
        fence, paragraph = None, None
        for i, text in enumerate(rows):
            marker = _re.match(r'^ {0,3}(`{3,}|~{3,})', text)
            if fence is not None:
                if (marker and marker[1][0] == fence[0] and len(marker[1]) >= len(fence)
                        and not text[marker.end():].strip()):
                    fence = None
                paragraph = None
                continue
            if marker:
                fence, paragraph = marker[1], None
                continue
            heading = _re.match(r'^ {0,3}(#{1,6})\s+(.+?)\s*#*\s*$', text)
            underline = _re.fullmatch(r' {0,3}(=+|-+)\s*', text)
            if heading:
                name, col = heading[2], text.index(heading[2])
                selection = Span(path, i + 1, i + 1, col + 1, col + len(name))
                found.append((i, len(heading[1]), name, selection))
                paragraph = None
            elif underline and paragraph is not None:
                title = ' '.join(row.strip() for row in rows[paragraph:i])
                col = len(rows[paragraph]) - len(rows[paragraph].lstrip())
                selection = Span(path, paragraph + 1, i, col + 1, len(rows[i - 1].rstrip()))
                found.append((paragraph, 1 if underline[1][0] == '=' else 2, title, selection))
                paragraph = None
            else:
                if not _paragraph_line(text):
                    paragraph = None
                elif paragraph is None:
                    paragraph = i
        for index, (start, level, name, selection) in enumerate(found):
            end = next((item[0] for item in found[index + 1:] if item[1] <= level), len(rows))
            yield Symbol(name, 'heading', Span(path, start + 1, end), selection,
                         signature='\n'.join(rows[start:selection.end]))
        return
    if extension == '.toml':
        # Triple-quoted values can contain lines which look like tables.
        quote = None
        for i, text in enumerate(rows):
            if quote is None:
                table = _re.match(r'^\s*(\[\[?)(.+?)(\]\]?)\s*(?:#.*)?$', text)
                if table and len(table[1]) == len(table[3]):
                    found.append((i, table[2], table.start(2)))
            quote = _toml_quote(text, quote)
        for index, (start, name, col) in enumerate(found):
            end = found[index + 1][0] if index + 1 < len(found) else len(rows)
            yield Symbol(name, 'table', Span(path, start + 1, end),
                         Span(path, start + 1, start + 1, col + 1, col + len(name)),
                         signature=rows[start])
        return
    python = extension in ('.py', '.pyi')
    masked, continued = (_python_masked(rows) if python else
                         (_masked(rows, rust=extension == '.rs'), set()))
    brace_language = extension in _BRACES or (not python and any('{' in row for row in masked))
    if extension == '.rs':
        masked = [_mask_rust_attributes(row) for row in masked]
        headers = _rust_header_rows(masked)
    else:
        headers = ((i, i) for i in range(len(rows)))
    ends = _brace_ends(masked) if brace_language else {}
    attachment_floor = 0
    for header, i in headers:
        text = rows[i]
        # The declaration starts here; its name may be indented on a later line.
        if top_level and rows[header][:1].isspace():
            continue
        stripped = masked[i].lstrip()
        indent = len(text) - len(text.lstrip())
        if extension == '.rs':
            definition = _rust_declaration(path, rows, masked, i)
        elif extension in ('.py', '.pyi'):
            match = _PYTHON.match(stripped)
            definition = ((match['kind'], match['name'],
                           Span(path, i + 1, i + 1, indent + match.start('name') + 1,
                                indent + match.end('name'))) if match else None)
        else:
            definition = None
            if (not stripped or stripped.startswith(('#', '//', '/*', '*', '}', ']'))
                    or _re.match(r'(if|else|for|while|switch|match|try|catch|return)\b', stripped)):
                continue
            if brace_language and '{' not in masked[i]:
                continue
            if not brace_language and not stripped.endswith(':'):
                continue
        if extension in ('.rs', '.py', '.pyi') and definition is None:
            continue
        if definition:
            kind, name, selection = definition
        else:
            kind, name = 'block', stripped.rstrip('{: ').strip()
            selection = Span(path, i + 1, i + 1, indent + 1, indent + len(name))
        if brace_language:
            end = _definition_end(masked, i, ends, kind if extension == '.rs' else None)
        else:
            end = i
            nesting = _nesting(masked[i])
            for j in range(i + 1, len(rows)):
                if j in continued:
                    end = j
                    continue
                if not rows[j].strip():
                    continue
                if nesting <= 0 and len(rows[j]) - len(rows[j].lstrip()) <= indent:
                    break
                nesting += _nesting(masked[j])
                end = j
        start = _attached(rows, header, attachment_floor)
        if extension == '.rs':
            # A same-line attributed item is not an attribute of the next item.
            attachment_floor = i + 1
        yield Symbol(name, kind, Span(path, start + 1, end + 1), selection,
                     signature='\n'.join(rows[header:i + 1]).strip())


def symbols(path, *, limit=LIMIT) -> list[Symbol]:
    """Print top-level lexical definitions with line numbers; return their locations.

    Multiline Markdown names join lines with spaces; selections retain the source layout.
    Rust impls use the target type's final path component, or a compact source spelling for
    non-path types such as references, arrays and tuples.
    """
    _check_limit(limit)
    path = _os.fspath(path)
    rows = _read(path)
    definitions = list(_definitions(path, rows, top_level=True))
    footer = f'{len(definitions)} symbols (lexical)'
    rows = [f'{symbol.selection.start}: {symbol.kind} {_clip(symbol.name)}\n'
            for symbol in definitions]
    whole_fits = sum(map(_size, rows)) + _size(footer) + 1 <= limit
    rendered = ''
    for index, row in enumerate(rows):
        remaining = len(definitions) - index - 1
        cut = f'... {remaining} more symbols; narrow with lines()\n'
        reserve = _size(cut) if remaining and not whole_fits else 0
        if _size(rendered) + _size(row) + reserve + _size(footer) + 1 > limit:
            rendered += f'... {len(definitions) - index} more symbols; narrow with lines()\n'
            break
        rendered += row
    _print(rendered + footer, limit)
    return _Results(definitions, 'symbols')


def block(path, at, *, limit=LIMIT) -> Span | None:
    """Print the smallest enclosing lexical definition at a line or first regex match.

    Includes attached doc comments, attributes and decorators; returns the displayed span.
    A cut names the next range. No match/definition prints a notice and returns None.
    """
    _check_limit(limit)
    path = _os.fspath(path)
    rows = _read(path)
    if isinstance(at, str):
        regex = _re.compile(at)
        number = next((i for i, row in enumerate(rows, 1) if regex.search(row)), None)
        if number is None:
            _print(f'no match for {at!r} in {_display_path(path)}', limit)
            return None
    elif isinstance(at, int):
        number = at
    else:
        raise TypeError('at must be a line number or regex string')
    if not 1 <= number <= len(rows):
        _print(f'{_display_path(path)}: {len(rows)} lines; line {number} is out of range', limit)
        return None
    candidates = [symbol.span for symbol in _definitions(path, rows)
                  if symbol.span.start <= number <= symbol.span.end]
    if not candidates:
        _print(f'no enclosing definition at line {number} in {_display_path(path)}', limit)
        return None
    span = min(candidates, key=lambda span: span.end - span.start)
    return _window(path, rows, span.start, span.end, limit)
