#!/usr/bin/env python3
"""Frames in parallel and the pools (docs/phase2-rav1d.md, steps 4 and 5): what a decoder is created
with, what its budget guard makes of it, a parse that waits for memory, what a panic of the decoder does,
and what the parse of two frames at a time takes.

  python testing/conformance/frames_check.py --tool <rav1g-dec.exe> --streams <dir> --out <dir>
                                             --large <name>[:<temporal units>] --small <name>[:<temporal units>]
                                             [--dense <name>[:<temporal units>]] [--key-frames <name>[:<temporal units>]]
                                             [--tool-args "<args>"] [--no-timing]

<dir> of --streams is what testing/conformance/prepare_streams.sh wrote. --large is a stream above
2560x1440 (where the library's defaults are four threads and four frames in parse), --small one at or below.
--key-frames is a stream of key frames only, whose frames wait for nothing of each other in their parse.
Every run decodes its stream with the reference check, and ends with the exit code its result has (a crash
while the decoder is released is a failure).

What is checked:

  - **What is created.** The CONFIGURATION line of the program (rav1g_decoder_configuration) against what
    the flags ask for: -parseframes 1 to 4 on as many threads, more frames than threads (as many frames as
    threads), four slots, and the library's defaults (no flag, and -t 0 -parseframes 0 -slots 0): four
    threads, four frames in parse and four slots for the large stream, one, one and two for the small one.
    With two fixed slots the default is one frame in parse.
  - **The budget guard.** With a budget (-budget) that holds the decoder of two frames in parse and the
    headroom the guard wants behind a decoder (128 MiB), the default tries four slots, then three
    slots, then one frame in parse on two slots as the budget shrinks. The log says so in "MEMORY
    headroom" lines and the stream decodes. A task that asks for four frames can also fall back. When
    even the smallest decoder would leave too little headroom, the guard still tries to create it. -headroom 48 is the guard without the headroom.
  - **A parse that waits for memory** (-parseopt poolwait: behind its first piece of a pool a frame finds
    the pool empty while an older frame holds a piece of it). The large and the small stream, with one
    frame in parse and with two and four: the frames are those of the reference, and the "MEMORY pools"
    line of the decoder says that tiles waited for the GPU to finish an older frame. And --dense, a
    stream whose frames come close to the worst case of the decoder's size (the lossless stream of the
    set), without the switch: it decodes, and the line says how often a tile found the pool empty (not a
    check: whether the frame on the GPU is through by then is a matter of timing).
  - **A panic of the decoder** in the parse of the third frame (-parseopt testpanic: on the thread of the
    decode call, on a worker thread with one frame in parse, and on a worker with more), while a frame is
    recorded (-panictest record:<frame>: with more than one frame in parse on the submission thread, while
    the frames behind it hold every pipeline slot, and while their tiles wait for memory as well), while a
    frame is set up with others in parse (-panictest setup:<frame>), and with --key-frames at the begin of
    a tile while the frames behind it are parsed and hold every slot (-panictest parse:<frame>), and while a
    flush waits for the frame in record (-flush): the task ends with an error that says so, and does not
    hang. The flush returns the error itself.
  - **Timing**, not a check: the large stream with one and with two frames in parse, in turns
    (-gputime). On WARP the stages run on the same processors, so the wall time of a frame is the
    rasteriser's; the time of the parse is what compares.

Written to --out: one log per run and summary.md (also appended to $GITHUB_STEP_SUMMARY when that is set).
Exit code 1 when a check fails, 2 when a run could not be done.
"""
import argparse
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import run as conformance  # noqa: E402  (run.py of this directory: the exit codes of the program)

# The margin the budget guard keeps at a creation (AV1_MEMORY_GUARD_MARGIN), MiB, and the headroom it
# wants behind a decoder (AV1_MEMORY_GUARD_HEADROOM).
MARGIN = 48
HEADROOM = 128
CONFIGURATION = re.compile(r'^CONFIGURATION .*?: threads (\d+) \(asked -?\d+\), frames in parse (\d+) \(asked -?\d+\), '
                           r'slots (\d+) \(asked -?\d+\); device buffers ([0-9.]+) MiB', re.M)
# (label, flags, (threads, frames in parse, slots) for the large stream, the same for the small one).
CREATED = (
    ('one frame in parse', '-parseframes 1 -t 2', (2, 1, 4), (2, 1, 2)),
    ('two, three slots', '-parseframes 2 -t 2 -slots 3', (2, 2, 3), (2, 2, 3)),
    ('two, four slots', '-parseframes 2 -t 4 -slots 4', (4, 2, 4), (4, 2, 4)),
    ('three', '-parseframes 3 -t 3', (3, 3, 4), (3, 3, 4)),
    ('four', '-parseframes 4 -t 8', (8, 4, 4), (8, 4, 4)),
    ('more frames than threads', '-parseframes 4 -t 2', (2, 2, 4), (2, 2, 3)),
    ('no flag', '', (4, 4, 4), (1, 1, 2)),
    ('the defaults of the library', '-parseframes 0 -t 0 -slots 0', (4, 4, 4), (1, 1, 2)),
    ('one, two slots', '-parseframes 1 -t 2 -slots 2', (2, 1, 2), (2, 1, 2)),
    ('the default frames in parse with two slots', '-parseframes 0 -t 4 -slots 2', (4, 1, 2), (4, 1, 2)),
)
# A panic of the decoder: (where, flags), with the small stream.
PANICS = (
    ('in the parse, on the thread of the decode call', '-parseopt testpanic -t 1'),
    ('in the parse, on a parser thread, one frame in parse', '-parseopt testpanic -t 4'),
    ('in the parse, on a parser thread, two frames in parse', '-parseopt testpanic -t 4 -parseframes 2'),
    ('in the parse, on a parser thread, three frames in parse', '-parseopt testpanic -t 8 -parseframes 3'),
    ('in the recording, one frame in parse', '-panictest record:3 -t 2'),
    ('in the recording, two frames in parse', '-panictest record:1 -t 2 -parseframes 2'),
    ('in the recording, four frames in parse', '-panictest record:1 -t 8 -parseframes 4'),
    ('in the recording, four frames in parse that wait for memory',
     '-panictest record:1 -t 8 -parseframes 4 -parseopt poolwait'),
    ('in the setup of a frame, one frame in parse', '-panictest setup:3 -t 2'),
    ('in the setup of a frame, two frames in parse', '-panictest setup:3 -t 4 -parseframes 2'),
)
# The same with the stream of key frames, one a temporal unit, and what the error has to say besides.
KEY_FRAME_PANICS = (
    ('in the parse, the frames behind it hold every slot', '-panictest parse:1 -t 8 -parseframes 4 -slots 3'),
    ('in the recording, while a flush waits for it', '-panictest record:1 -t 2 -parseframes 2 -slots 4 -flush 4',
     'the flush before temporal unit 4 failed'),
)
TIMERS = ('wall between decoded frames', 'cpu entropy/tile decode, wall', 'cpu entropy/tile decode, thread sum',
          'cpu decode thread, setup to submit', 'decode call (aom_codec_decode)')
TIMING = (('1 frame in parse, 2 threads', '-parseframes 1 -t 2'), ('2 frames in parse, 2 threads', '-parseframes 2 -t 2'),
          ('2 frames in parse, 3 threads', '-parseframes 2 -t 3'), ('3 frames in parse, 3 threads', '-parseframes 3 -t 3'))
ROUNDS = 2


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--tool', required=True)
    parser.add_argument('--streams', required=True)
    parser.add_argument('--out', required=True)
    parser.add_argument('--large', required=True)
    parser.add_argument('--small', required=True)
    parser.add_argument('--dense', default='', help='a stream whose frames come close to the worst case of its size')
    parser.add_argument('--key-frames', default='', help='a stream of key frames only')
    parser.add_argument('--tool-args', default='')
    parser.add_argument('--no-timing', action='store_true')
    args = parser.parse_args()
    tool = os.path.abspath(args.tool)
    out = os.path.abspath(args.out)
    os.makedirs(out, exist_ok=True)

    manifest = {}
    with open(os.path.join(args.streams, 'manifest.txt'), encoding='utf-8') as f:
        for line in f:
            name = re.search(r'(?:^|\s)-name\s+(\S+)', line)
            if name:
                manifest[name.group(1)] = line.split()
    streams = {}
    for which in ('large', 'small', 'dense', 'key_frames'):
        name, limit = (getattr(args, which).split(':') + [''])[:2]
        if name and name not in manifest:
            print('ERROR %s is not a stream of the manifest' % name)
            return 2
        streams[which] = (name, ['-limit', limit] if limit else [])
    (large, large_limit), (small, small_limit) = streams['large'], streams['small']

    problems = []
    runs = [0]

    def run(name, limit, flags, label, timeout=1200):
        """One task: (text, RESULT status, configuration or None); a run that does not end counts as hung."""
        runs[0] += 1
        command = [tool] + args.tool_args.split() + manifest[name] + flags.split() + limit
        log = os.path.join(out, 'run%02d.log' % runs[0])
        code = None
        try:
            done = subprocess.run(command, cwd=args.streams, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                  timeout=timeout)
            code = done.returncode
            text = done.stdout.decode('utf-8', 'replace').replace('\r', '')
        except subprocess.TimeoutExpired as hung:
            text = (hung.stdout or b'').decode('utf-8', 'replace').replace('\r', '') + \
                '\nHUNG: the run did not end within %d s\n' % timeout
        with open(log, 'w', encoding='utf-8') as f:
            f.write('# %s: %s %s\n%s' % (label, name, flags, text))
        result = re.search(r'^RESULT\s.*?\bstatus=(\S+)', text, re.M)
        status = result.group(1) if result else 'none'
        # A crash behind the result, while the decoder is released, shows only here.
        if code is not None and code != conformance.EXIT_CODES.get(status):
            problems.append('%s, %s (%s): the process ended with exit code %s behind the result "%s"' % (
                name, label, flags, conformance.exit_code_text(code), status))
        created = CONFIGURATION.search(text)
        return (text, status,
                (int(created.group(1)), int(created.group(2)), int(created.group(3)), float(created.group(4)))
                if created else None)

    summary = ['## Frames in parallel: what is created, the budget guard, a panic', '',
               '| Stream | Asked for | Flags | Threads | Frames in parse | Slots | Device buffers, MiB | Frames |',
               '| --- | --- | --- | ---: | ---: | ---: | ---: | --- |']
    sizes = {}
    for name, limit, column in ((large, large_limit, 2), (small, small_limit, 3)):
        for row in CREATED:
            label, flags, expected = row[0], row[1], row[column]
            text, status, created = run(name, limit, flags, label)
            where = '%s, %s (%s)' % (name, label, flags)
            if status != 'pass':
                problems.append('%s: the stream did not decode as its reference says (status %s)' % (where, status))
            if not created:
                problems.append('%s: no CONFIGURATION line' % where)
                continue
            if created[:3] != expected:
                problems.append('%s: created with threads %d, frames in parse %d, slots %d; expected %d, %d, %d' % (
                    (where,) + created[:3] + expected))
            sizes[(name, label)] = created[3]
            summary.append('| %s | %s | `%s` | %d | %d | %d | %.1f | %s |' % (
                name, label, flags, created[0], created[1], created[2], created[3],
                'as the reference' if status == 'pass' else status))
            print('%s: threads %d, frames in parse %d, slots %d, %.1f MiB, %s' % ((where,) + created + (status,)))

    # The budget guard, on the large stream. Its headroom: a decoder that would leave less than HEADROOM
    # of the budget is created with fewer slots and frames in parse, down to the smallest, and never
    # refused for it. The budgets are fixed by the sizes measured above.
    one = sizes.get((large, 'one, two slots'))
    two = sizes.get((large, 'two, three slots'))
    four = sizes.get((large, 'two, four slots'))
    summary += ['', '| Budget, MiB | Flags | Frames in parse | Slots | Device buffers, MiB | The guard says |',
                '| ---: | --- | ---: | ---: | ---: | --- |']
    if one and two and four and four > two > one:
        # Rounded up, so that a budget "for" a decoder holds it and its headroom.
        fits_one = int(one) + 1 + HEADROOM
        fits_two = int(two) + 1 + HEADROOM
        fits_four = int(four) + 1 + HEADROOM
        assert fits_one < int(two) + HEADROOM and fits_two < int(four) + HEADROOM
        as_asked = 'created as asked'
        smaller = 'created in place of'
        smallest = 'there is no smaller decoder'
        for budget, flags, expected, words in (
                (fits_four, '-parseframes 0 -t 0 -slots 0', (4, 4, 4), as_asked),
                (fits_two, '-parseframes 0 -t 0 -slots 0', (4, 2, 3), smaller),
                (fits_two, '-parseframes 2 -t 2 -slots 3', (2, 2, 3), as_asked),
                (fits_two - 2, '-parseframes 0 -t 0 -slots 0', (4, 1, 2), smaller),
                (fits_two - 2, '-parseframes 2 -t 2', (2, 1, 2), smaller),
                # Explicit requests use the same fallback.
                (fits_two, '-slots 4', (4, 2, 3), smaller),
                (fits_two, '-parseframes 4 -t 8', (8, 2, 3), smaller),
                (fits_four, '-slots 4', (4, 4, 4), as_asked),
                # The smallest decoder does not leave the headroom: it is created all the same, because
                # the margin holds. And with the margin as the headroom, the guard of the builds before.
                (fits_one - 2, '-parseframes 0 -t 0 -slots 0', (4, 1, 2), smallest),
                # Three fixed slots: as many frames in parse as slots.
                (int(two) + 1 + MARGIN, '-slots 3 -headroom %d' % MARGIN, (4, 3, 3), as_asked),
                (int(four) + 1 + MARGIN, '-slots 4 -headroom 1', (4, 4, 4), as_asked)):
            flags = '%s -budget %d' % (flags, budget)
            text, status, created = run(large, large_limit, flags + ' -v', 'budget guard')
            where = '%s, %s' % (large, flags)
            lines = re.findall(r'MEMORY headroom: .*', text)
            line = lines[-1] if lines else ''
            if status != 'pass':
                problems.append('%s: the stream did not decode as its reference says (status %s): the headroom '
                                'must not make a task fail' % (where, status))
            if not created or created[:3] != expected:
                problems.append('%s: created with %s; threads %d, frames in parse %d, slots %d were expected' % (
                    (where, 'threads %d, frames in parse %d, slots %d' % created[:3] if created else 'no CONFIGURATION line')
                    + expected))
            if words not in line:
                problems.append('%s: the last "MEMORY headroom" line does not say "%s": %s' % (
                    where, words, line or 'no such line'))
            if words == smaller and not any('not created so' in l for l in lines[:-1]):
                problems.append('%s: no "MEMORY headroom" line for the decoder that was not created' % where)
            if not re.search(r'MEMORY budget: .*: accepted', text):
                problems.append('%s: no "MEMORY budget: ... accepted" line' % where)
            summary.append('| %d | `%s` | %s | %s | %s | %s |' % (
                budget, flags, created[1] if created else '?', created[2] if created else '?',
                '%.1f' % created[3] if created else '?', (line or 'nothing').replace('|', '/')))
            print('%s: %s' % (where, ' // '.join(lines) if lines else 'no MEMORY headroom line'))
    else:
        problems.append('%s: the decoders of one frame in parse, of two and of four slots (%s, %s, %s MiB) do not '
                        'grow in this order' % (large, one, two, four))

    # A parse that waits for memory: the test switch of the pools, and a stream that fills them.
    pools_line = re.compile(r'MEMORY pools: .* a tile waited for a chunk (\d+) times for the GPU to finish an older '
                            r'frame and (\d+) times for a frame in parse in front of its own')
    summary += ['', '| A parse that waits for memory | Flags | Frames | Waits for the GPU | Waits for a frame in front |',
                '| --- | --- | --- | ---: | ---: |']
    waits = [(name, limit, label, flags + ' -parseopt poolwait', True)
             for name, limit in ((large, large_limit), (small, small_limit))
             for label, flags in (('one frame in parse', '-parseframes 1 -t 2'), ('two', '-parseframes 2 -t 2'),
                                  ('four', '-parseframes 4 -t 8'))]
    if args.dense:
        dense, dense_limit = streams['dense']
        waits += [(dense, dense_limit, 'a stream near the worst case, %s' % label, flags, False)
                  for label, flags in (('one frame in parse', '-parseframes 1 -t 1'), ('two', '-parseframes 2 -t 2'))]
    for name, limit, label, flags, must_wait in waits:
        text, status, _ = run(name, limit, flags + ' -v', 'pools', timeout=900)
        where = '%s, %s (%s)' % (name, label, flags)
        line = pools_line.search(text)
        if 'HUNG:' in text:
            problems.append('%s: the task did not end' % where)
        if status != 'pass':
            problems.append('%s: the stream did not decode as its reference says (status %s)' % (where, status))
        if not line:
            problems.append('%s: no "MEMORY pools" line' % where)
        elif must_wait and int(line.group(1)) == 0:
            problems.append('%s: no tile waited for the GPU to finish an older frame' % where)
        summary.append('| %s, %s | `%s` | %s | %s | %s |' % (
            name, label, flags, 'as the reference' if status == 'pass' else status,
            line.group(1) if line else '?', line.group(2) if line else '?'))
        print('%s: status %s, %s' % (where, status, line.group(0) if line else 'no MEMORY pools line'))

    # A panic of the decoder: an error that says so, and an end.
    summary += ['', '| A panic | Flags | The task |', '| --- | --- | --- |']
    panics = [(small, small_limit) + case for case in PANICS]
    if args.key_frames:
        panics += [streams['key_frames'] + case for case in KEY_FRAME_PANICS]
    for name, limit, label, flags, *words in panics:
        text, status, _ = run(name, limit, flags, 'panic', timeout=300)
        where = '%s, a panic %s (%s)' % (name, label, flags)
        said = all(word in text for word in ['stopped with a panic'] + words)
        if 'HUNG:' in text:
            problems.append('%s: the task did not end' % where)
        if not said:
            problems.append('%s: the log does not say %s' % (where, ' and '.join(
                '"%s"' % word for word in ['stopped with a panic'] + words)))
        if status == 'pass':
            problems.append('%s: the task passed, so the panic was not reached' % where)
        summary.append('| %s | `%s` | %s |' % (label, flags, 'hung' if 'HUNG:' in text else (
            'ended with the error of the panic' if said and status != 'pass' else 'status %s' % status)))
        print('%s: status %s, %s' % (where, status, 'the panic is reported' if said else 'no report of the panic'))

    if not args.no_timing:
        summary += ['', 'Timing of %s, ms a frame (the mean of %d runs in turns; not a check). On WARP the stages run '
                    'on the processors the parse runs on.' % (large, ROUNDS), '',
                    '| | ' + ' | '.join(TIMERS) + ' |', '| --- |' + ' ---: |' * len(TIMERS)]
        totals = {label: [[] for _ in TIMERS] for label, _ in TIMING}
        for _ in range(ROUNDS):
            for label, flags in TIMING:
                text, status, _ = run(large, large_limit, flags + ' -gputime', 'timing')
                if status != 'pass':
                    problems.append('%s, timing run with %s: status %s' % (large, flags, status))
                for at, timer in enumerate(TIMERS):
                    line = re.search(r'^GPUTIME %s\s+\d+\s+([0-9.]+)' % re.escape(timer), text, re.M)
                    if line:
                        totals[label][at].append(float(line.group(1)))
        for label, _ in TIMING:
            means = ['%.2f' % (sum(values) / len(values)) if values else '?' for values in totals[label]]
            summary.append('| %s | %s |' % (label, ' | '.join(means)))
            print('timing, %s: %s' % (label, ', '.join('%s %s' % pair for pair in zip(TIMERS, means))))

    summary += ['', 'Checks: ' + ('all passed.' if not problems else '%d failed.' % len(problems)), '']
    summary += ['- ' + problem for problem in problems]
    text = '\n'.join(summary) + '\n'
    with open(os.path.join(out, 'summary.md'), 'w', encoding='utf-8') as f:
        f.write(text)
    step_summary = os.environ.get('GITHUB_STEP_SUMMARY')
    if step_summary:
        with open(step_summary, 'a', encoding='utf-8') as f:
            f.write(text)
    for problem in problems:
        print('FAIL %s' % problem)
    print('frames check: %s' % ('all checks passed' if not problems else '%d checks failed' % len(problems)))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main())
