"""A language server that knows each name by its spelling, for tests that compare reads.

Arguments: the project folder, and a file that gets the method of every request. The requests
about a file whose address ends as `<that file>.refused` says are refused as too early.
"""
import json
import re
import sys
from pathlib import Path

DECLARED = re.compile(r"\b(?:fn|struct|enum|trait|class|const|macro_rules!|function|interface"
                      r"|def)\s+((?:r#)?\w+)"
                      r"|^\s*(?:pub )?'?([\w-]+)'?(?:: | = )", re.MULTILINE)
RENAMED = re.compile(r'\b(\w+)(?:::\{self)? as (\w+)')
# `//= Name Type`: a name that a macro gives a type, which only an expansion tells.
EXPANDED = re.compile(r'^//= (\w+) (\w+)$', re.MULTILINE)
# What Java writes a type before.
JAVA_TYPED = re.compile(r'\b([A-Z]\w*) ([a-z]\w*)(?=[(;])')
EXPORTED = re.compile(r'^export default class (\w+)', re.MULTILINE)
IMPORTED = re.compile(r'^import (\w+),', re.MULTILINE)
# A value and the type it is made of, and a variant after its type.
INFERRED = re.compile(r'\b(\w+) = (?:new |\|\| )?([A-Z]\w*)\b')
VARIANT = re.compile(r'\benum (\w+) {\s*(\w+)')
# A type before what it extends or implements, as Python and TypeScript write it, and Rust.
HEADER = re.compile(r'\bclass (\w+)(?:\(| implements )(\w+)')
IMPLEMENTED = re.compile(r'\bimpl (?:(\w+) for )?(\w+)')
# In TypeScript, quoted text is one name.
WORDS = {'.rs': re.compile(r'(?:r#)?\w+'), '.py': re.compile(r'\w+'),
         '.java': re.compile(r'\w+'),
         '.ts': re.compile(r"(?<=')[^'\n]+(?=')|\w+")}

names = []
declared = {}
# The name of a Python module refers to its file: the empty range at the start.
modules = {}
types = {}
supertypes = {}
implementations = {}


def location(uri, text, start, end):
    line = text.count('\n', 0, start)
    first = text.rfind('\n', 0, start) + 1
    return {'uri': uri, 'range': {'start': {'line': line, 'character': start - first},
                                  'end': {'line': line, 'character': end - first}}}


def read_project(root):
    files = [(path, path.read_text()) for path in sorted(root.iterdir()) if path.suffix in WORDS]
    renamed = {match[2]: match[1] for _, text in files for match in RENAMED.finditer(text)}
    exported = [match[1] for _, text in files for match in EXPORTED.finditer(text)]
    renamed |= {match[1]: exported[0] for _, text in files if exported
                for match in IMPORTED.finditer(text)}
    for _, text in files:
        renamed |= dict(EXPANDED.findall(text))
    known = lambda name: renamed.get(name, name)
    for path, text in files:
        uri = path.as_uri()
        if path.suffix == '.java':
            types.update((match[2], match[1]) for match in JAVA_TYPED.finditer(text))
        else:
            types.update((match[1], known(match[2])) for match in INFERRED.finditer(text))
        types.update((match[2], match[1]) for match in VARIANT.finditer(text))
        blocks = list(IMPLEMENTED.finditer(text))
        for match in HEADER.finditer(text):
            supertypes[match[1]] = known(match[2])
            if ' implements ' in match[0]:
                place = location(uri, text, *match.span(1))
                implementations.setdefault(known(match[2]), []).append(place)
        for match in blocks:
            if match[1]:
                place = location(uri, text, *match.span(2))
                implementations.setdefault(known(match[1]), []).append(place)
        if path.suffix == '.py':
            modules[path.stem] = location(uri, text, 0, 0)
        for match in WORDS[path.suffix].finditer(text):
            name = known(match[0].removeprefix('r#'))
            if name == 'Self':
                name = known([one[2] for one in blocks if one.start() < match.start()][-1])
            names.append((name, location(uri, text, *match.span())))
        for match in DECLARED.finditer(text):
            group = 1 if match[1] else 2
            name = match[group].removeprefix('r#')
            declared.setdefault(name, location(uri, text, *match.span(group)))


def name_at(params):
    uri, at = params['textDocument']['uri'], params['position']
    # Quoted text can be asked about at its opening quote, one character before the name.
    for character in (at['character'], at['character'] + 1):
        for name, place in names:
            start, end = place['range']['start'], place['range']['end']
            if (place['uri'] == uri and start['line'] == at['line']
                    and start['character'] <= character < end['character']):
                return name
    return None


def hierarchy_item(name):
    place = declared[name]
    return {'name': name, 'kind': 5, 'uri': place['uri'], 'range': place['range'],
            'selectionRange': place['range']}


def is_refused(params):
    refused = Path(sys.argv[2] + '.refused')
    address = (params or {}).get('textDocument', {}).get('uri', '')
    return refused.exists() and address.endswith(refused.read_text())


def send(message):
    payload = json.dumps({'jsonrpc': '2.0', **message}).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(payload)}\r\n\r\n'.encode() + payload)
    sys.stdout.buffer.flush()


read_project(Path(sys.argv[1]))
while True:
    length = 0
    while (line := sys.stdin.buffer.readline()) not in (b'\r\n', b'\n'):
        if not line:
            sys.exit(0)
        if line.lower().startswith(b'content-length:'):
            length = int(line.split(b':')[1])
    message = json.loads(sys.stdin.buffer.read(length))
    method = message.get('method')
    if method == 'exit':
        break
    if 'id' not in message:
        continue
    with open(sys.argv[2], 'a') as requests:
        requests.write(f'{method}\n')
    if is_refused(message.get('params')):
        refusal = {'code': -32801, 'message': 'content modified'}
        send({'id': message['id'], 'error': refusal})
        continue
    result = None
    if method == 'initialize':
        result = {'capabilities': {'positionEncoding': 'utf-16', 'textDocumentSync': 1,
                                   'definitionProvider': True, 'referencesProvider': True,
                                   'typeDefinitionProvider': True,
                                   'implementationProvider': True,
                                   'typeHierarchyProvider': True}}
    elif method == 'textDocument/definition':
        name = name_at(message['params'])
        found = declared.get(name) or modules.get(name)
        result = [found] if found else []
    elif method == 'textDocument/references':
        name = name_at(message['params'])
        result = [place for one, place in names if one == name and name in declared]
    elif method == 'textDocument/typeDefinition':
        name = name_at(message['params'])
        if message['params']['textDocument']['uri'].endswith('.java'):
            # A Java value whose type is not written is called after it.
            types.setdefault(name, name.capitalize())
        found = declared.get(types.get(name, name))
        result = [found] if found else []
    elif method == 'textDocument/implementation':
        result = implementations.get(name_at(message['params']), [])
    elif method == 'textDocument/prepareTypeHierarchy':
        name = name_at(message['params'])
        result = [hierarchy_item(name)] if name in declared else []
    elif method == 'typeHierarchy/supertypes':
        above = supertypes.get(message['params']['item']['name'])
        result = [hierarchy_item(above)] if above in declared else []
    send({'id': message['id'], 'result': result})
    if method == 'initialize':
        # Announced work that has ended lets a read take the server as ready.
        for value in ({'kind': 'begin', 'title': 'analysis'}, {'kind': 'end'}):
            send({'method': '$/progress', 'params': {'token': 'analysis', 'value': value}})
