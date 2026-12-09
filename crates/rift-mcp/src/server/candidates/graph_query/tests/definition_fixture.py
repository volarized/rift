"""Recorded definition and call hierarchy responses for package-target inventory tests."""
import json
import re
import sys

sources = {}


def send(identifier, result):
    payload = json.dumps({'jsonrpc': '2.0', 'id': identifier, 'result': result}).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(payload)}\r\n\r\n'.encode() + payload)
    sys.stdout.buffer.flush()


def notify(method, params):
    payload = json.dumps({'jsonrpc': '2.0', 'method': method, 'params': params}).encode()
    sys.stdout.buffer.write(f'Content-Length: {len(payload)}\r\n\r\n'.encode() + payload)
    sys.stdout.buffer.flush()


def item(name, uri, number, line, start):
    return {'name': name, 'kind': 12, 'uri': uri,
            'range': {'start': {'line': number, 'character': 0},
                      'end': {'line': number, 'character': len(line)}},
            'selectionRange': {'start': {'line': number, 'character': start},
                               'end': {'line': number, 'character': start + len(name)}}}


while True:
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            sys.exit(0)
        if line in (b'\r\n', b'\n'):
            break
        name, value = line.decode().split(':', 1)
        headers[name.lower()] = value.strip()
    message = json.loads(sys.stdin.buffer.read(int(headers['content-length'])))
    method = message.get('method')
    params = message.get('params', {})
    identifier = message.get('id')
    if method == 'exit':
        break
    if method == 'textDocument/didOpen':
        document = params['textDocument']
        sources[document['uri']] = document['text']
    if identifier is None:
        continue
    if method == 'initialize':
        result = {'capabilities': {'positionEncoding': 'utf-16', 'textDocumentSync': 1,
                                   'definitionProvider': True,
                                   'callHierarchyProvider': True}}
    elif method == 'textDocument/definition':
        uri = params['textDocument']['uri']
        position = params['position']
        line = sources[uri].splitlines()[position['line']]
        word = re.search(r'[A-Za-z_][A-Za-z_0-9]*$', line[:position['character'] + 1])
        name = word.group() if word else ''
        if name == 'to_string':
            result = [{'uri': sys.argv[1], 'range': {'start': {'line': 0, 'character': 7},
                                                     'end': {'line': 0, 'character': 16}}}]
        elif name == 'unknown':
            result = [{'uri': sys.argv[2], 'range': {'start': {'line': 0, 'character': 7},
                                                     'end': {'line': 0, 'character': 14}}}]
        elif name == 'local':
            result = [{'uri': uri, 'range': {'start': {'line': 0, 'character': 7},
                                             'end': {'line': 0, 'character': 12}}}]
        else:
            result = []
    elif method == 'textDocument/prepareCallHierarchy':
        # Only the installed `to_string` declaration prepares an item; local
        # declarations keep their calls from definitions.
        uri = params['textDocument']['uri']
        position = params['position']
        lines = sources.get(uri, '').splitlines()
        line = lines[position['line']] if position['line'] < len(lines) else ''
        before = re.search(r'[A-Za-z_0-9]*$', line[:position['character']]).group()
        after = re.match(r'[A-Za-z_0-9]*', line[position['character']:]).group()
        if before + after == 'to_string':
            result = [item('to_string', uri, position['line'], line,
                           position['character'] - len(before))]
        else:
            result = []
    elif method == 'callHierarchy/outgoingCalls':
        caller = params['item']
        if caller['name'] == 'to_string':
            lines = sources.get(caller['uri'], '').splitlines()
            result = [{'to': item('helper', caller['uri'], number, line, line.index('helper')),
                       'fromRanges': []}
                      for number, line in enumerate(lines) if line.startswith('pub fn helper')]
        else:
            result = []
    else:
        result = None
    send(identifier, result)
    if method == 'initialize':
        # Announced work that has ended lets a call hierarchy walk read the engine as ready.
        notify('$/progress', {'token': 'fixture/analysis',
                              'value': {'kind': 'begin', 'title': 'analysis'}})
        notify('$/progress', {'token': 'fixture/analysis', 'value': {'kind': 'end'}})
