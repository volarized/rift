"""A language server that knows each name by its spelling, for tests that compare reads.

Arguments: the project folder, and a file that gets the method of every request.
"""
import json
import re
import sys
from pathlib import Path

DECLARED = re.compile(r"\b(?:fn|struct|trait|const|macro_rules!|function|interface|def)\s+(\w+)"
                      r"|^\s*(?:pub )?'?([\w-]+)'?(?:: | = )", re.MULTILINE)
RENAMED = re.compile(r'\b(\w+) as (\w+)')
# In TypeScript, quoted text is one name.
WORDS = {'.rs': re.compile(r'\w+'), '.py': re.compile(r'\w+'),
         '.ts': re.compile(r"(?<=')[^'\n]+(?=')|\w+")}

names = []
declared = {}
# The name of a Python module refers to its file: the empty range at the start.
modules = {}


def location(uri, text, start, end):
    line = text.count('\n', 0, start)
    first = text.rfind('\n', 0, start) + 1
    return {'uri': uri, 'range': {'start': {'line': line, 'character': start - first},
                                  'end': {'line': line, 'character': end - first}}}


def read_project(root):
    files = [(path, path.read_text()) for path in sorted(root.iterdir()) if path.suffix in WORDS]
    renamed = {match[2]: match[1] for _, text in files for match in RENAMED.finditer(text)}
    for path, text in files:
        uri = path.as_uri()
        if path.suffix == '.py':
            modules[path.stem] = location(uri, text, 0, 0)
        for match in WORDS[path.suffix].finditer(text):
            name = renamed.get(match[0], match[0])
            names.append((name, location(uri, text, *match.span())))
        for match in DECLARED.finditer(text):
            group = 1 if match[1] else 2
            declared.setdefault(match[group], location(uri, text, *match.span(group)))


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
    result = None
    if method == 'initialize':
        result = {'capabilities': {'positionEncoding': 'utf-16', 'textDocumentSync': 1,
                                   'definitionProvider': True, 'referencesProvider': True}}
    elif method == 'textDocument/definition':
        name = name_at(message['params'])
        found = declared.get(name) or modules.get(name)
        result = [found] if found else []
    elif method == 'textDocument/references':
        name = name_at(message['params'])
        result = [place for one, place in names if one == name and name in declared]
    send({'id': message['id'], 'result': result})
    if method == 'initialize':
        # Announced work that has ended lets a read take the server as ready.
        for value in ({'kind': 'begin', 'title': 'analysis'}, {'kind': 'end'}):
            send({'method': '$/progress', 'params': {'token': 'analysis', 'value': value}})
