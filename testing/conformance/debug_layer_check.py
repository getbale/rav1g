#!/usr/bin/env python3
"""The messages of the D3D12 debug layer in a log of rav1g-dec (-debuglayer, -gpuvalidation): fails on every
corruption, error or warning whose id is not one of the harmless ones named here, so that a new message is
seen, and on a log that does not hold what the layer said.

  python testing/conformance/debug_layer_check.py <log> [--gpu-validation]

The harmless ones come with the creation of buffers and say nothing about what the decoder does with them:

  1328  CREATERESOURCE_STATE_IGNORED: a buffer is created in the state COMMON whatever state is asked for
        (the first use promotes it).
  1318  a readback or upload heap with the write combine property "can have a large performance impact".

Messages of the severities "info" and "message" are counted and never fail (1016: GPU-based validation is on).

Checked besides: the layer was on (a machine without the Graphics Tools feature decodes without it and says
so), with GPU-based validation when --gpu-validation asks for it; the layer threw no message away; every
message it stored is in the log.

Exit code: 0 nothing but harmless messages, 1 a check failed, 2 the log could not be read.
"""
import argparse
import collections
import os
import re
import sys

HARMLESS = {1318, 1328}
# D3D12_MESSAGE_SEVERITY. The first three fail.
SEVERITIES = ('corruption', 'error', 'warning', 'info', 'message')
WARNING = 2
SHOWN = 10


def check(lines, gpu_validation):
    """Returns (problems, lines for the summary)."""
    problems = []
    on = [line for line in lines if line.startswith('DEBUGLAYER on')]
    if not on:
        said = [line for line in lines if line.startswith('DEBUGLAYER not available')]
        problems.append('the debug layer was not on: %s' % (said[0] if said else 'no "DEBUGLAYER on" line'))
    elif gpu_validation and 'with GPU-based validation' not in on[0]:
        problems.append('the debug layer was on without GPU-based validation')
    stored = 0
    messages = []
    for line in lines:
        count = re.match(r'DEBUGLAYER (\d+) messages stored, (\d+) discarded by the limit', line)
        if count:
            stored += int(count.group(1))
            if int(count.group(2)):
                problems.append('the layer threw %s messages away' % count.group(2))
        message = re.match(r'DEBUGLAYER \[severity (\d+), id (\d+)\] (.*)', line)
        if message:
            messages.append((int(message.group(1)), int(message.group(2)), message.group(3)))
    if on and not any(re.match(r'DEBUGLAYER \d+ messages stored', line) for line in lines):
        problems.append('the log does not say how many messages the layer stored')
    if len(messages) != stored:
        problems.append('%d messages stored, %d in the log' % (stored, len(messages)))
    counts = collections.Counter((severity, number) for severity, number, _ in messages)
    summary = ['%d x id %d (%s)%s' % (
        count, number, SEVERITIES[severity] if severity < len(SEVERITIES) else severity,
        ', harmless' if number in HARMLESS else '') for (severity, number), count in sorted(counts.items())]
    unknown = [message for message in messages if message[0] <= WARNING and message[1] not in HARMLESS]
    if unknown:
        problems.append('%d messages that are not known to be harmless' % len(unknown))
        for (severity, number, text), count in collections.Counter(unknown).most_common(SHOWN):
            problems.append('%d x [%s, id %d] %s' % (count, SEVERITIES[severity], number, text))
    return problems, summary


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n', 1)[0])
    parser.add_argument('log', help='what rav1g-dec printed')
    parser.add_argument('--gpu-validation', action='store_true', help='the run has -gpuvalidation')
    args = parser.parse_args()
    try:
        with open(args.log, encoding='utf-8', errors='replace') as f:
            lines = f.read().splitlines()
    except OSError as error:
        print('debug_layer_check.py: %s' % error)
        return 2
    problems, summary = check(lines, args.gpu_validation)
    text = ['Debug layer: %s' % ('; '.join(summary) if summary else 'no message')]
    text += ['FAILED %s' % problem for problem in problems]
    print('\n'.join(text))
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a', encoding='utf-8') as f:
            f.write('\n' + ''.join('- %s\n' % line for line in text))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main())
