"""Lost frames: every picture the decoder puts out is right, and only those are missing that depend on what
was lost (docs/phase2-rav1d.md, "Lost frames").

Damages single OBUs of streams of the conformance set, in the ways a stream gets damaged:

- tiles: the second half of the tile data of a frame is gone;
- header: a frame OBU ends in its frame header (that of a show_existing_frame is empty);
- groups: a frame has a header and no tile group (its OBU_FRAME says it is an OBU_FRAME_HEADER);
- size: an OBU says it is larger than the temporal unit;
- sequence: a sequence header ends early;
- metadata: a metadata OBU ends early.

A further stream is whole, and its decoder is told once that memory is short (-budgetshort): the palette
buffer of a hidden frame is refused, and the frame is lost although nothing of it is damaged.

What has to come out is worked out here, independently of the decoder, from the frame headers of the
undamaged stream: a frame that cannot be decoded is lost, and the reference slots it was to refresh hold
nothing any more (all eight when its header cannot be read: it may have been a frame for any of them); a
frame that names such a slot is lost too, and a show_existing_frame of one shows nothing (a key frame that
is shown is the frame of every slot from there on, AV1 7.21). Behind a sequence header that cannot be read
nothing is decoded up to the next one. The other frames of the temporal unit are decoded. The md5 of a
frame that comes out is that of the same temporal unit in the reference of the whole stream (one frame a
temporal unit). Damaged copies of a stream follow each other in one task: each starts with a sequence
header and a key frame, and is right again from there. Checked, each task with -continue_on_error:

- the frames out are exactly the frames worked out here, in order, with their md5;
- every error is that of a damaged frame (RAV1G_STATUS_CORRUPT_FRAME), none says that the decoder cannot
  decode the stream, which an application may take as a reason to go on with another decoder (the one error
  of the refused buffer says that there was no memory for the frame);
- with one frame in parse, the decode calls that return an error are as many as the temporal units that
  lost something (with more, a failed parse is told by a later call);
- no task loses the D3D12 device, and the program ends as it should.

usage: python lost_frames_check.py --streams <conformance streams> --out <directory>
           --tool <rav1g-dec.exe> [--tool-args "<args>"] [--frames-in-parse N]

The damaged streams are written into <streams>/lost and removed at the end; --out gets logs and md5 lists
only, no stream.

Exit code: 0 everything as it should be, 1 a check failed, 2 the check could not be done.
"""

import argparse
import collections
import os
import re
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cut_tile  # noqa: E402
import random_access_check as rac  # noqa: E402

# (stream of the set, its damaged copies). A copy is a list of (damage, temporal unit, frame header in it,
# from 0; a sequence header has no number).
CASES = [
    # One tile, 352x288, 10 temporal units: hidden frames, show_existing_frame, seven references in use.
    ('aom/av1-1-b8-23-film_grain-50.ivf', [
        [('tiles', 1, 0)],
        [('tiles', 0, 0)],
        [('header', 0, 0)],
        [('header', 1, 1)],
        [('groups', 1, 2)],
        [('size', 1, 1)],
        [('tiles', 5, 1)],
        [('header', 6, 0)],
        [('metadata', 5, 1), ('groups', 7, 0)],
        [('sequence', 0, None)],
        [],
    ]),
    # Eight tiles, 1920x1080, 10 bits, 40 temporal units: a key frame every 16, a pyramid of hidden frames
    # that few frames depend on.
    ('svt/syn-tiles-10b-1080p.ivf', [
        [('tiles', 1, 2), ('metadata', 5, 0), ('header', 9, 1), ('sequence', 16, None), ('groups', 33, 1),
         ('size', 37, 1)],
    ]),
]
# (stream of the set, temporal unit and frame header in it of the frame that gets no palette buffer, its number
# in decode order without the show_existing_frames, options). Every frame of the stream allows screen content
# tools, so each of the first four asks for the buffer of its slot; the third is hidden, and every picture but two
# of the stream depends on it.
REFUSED = ('aom/av1-1-b8-24-monochrome.ivf', 1, 1, 2, '-aom_md5 -slots 4 -budget 2000 -budgetshort 2')
NO_PALETTE = 'No palette buffer for a frame that allows screen content tools'
WORK = 'lost'
DEVICE_REMOVED = 'the D3D12 device was removed'
# The text of RAV1G_STATUS_CORRUPT_FRAME.
CORRUPT_FRAME = 'Corrupt frame detected'

OBU_METADATA = 5
FRAME_OBUS = (rac.OBU_FRAME_HEADER, rac.OBU_FRAME)
# What a slot holds: nothing was decoded into it; a frame; a frame that was lost.
EMPTY, WHOLE, LOST = range(3)
# A size field that is this much too large goes past the end of any temporal unit of the set.
OVERSIZE = 1 << 24


class Failed(Exception):
    pass


def damaged_unit(obus, damages):
    """The bytes of a temporal unit with the damages of it: {frame header or None: damage}."""
    out = b''
    frame = -1
    for obu_type, head, payload in obus:
        size = None
        whole = len(payload)
        if obu_type == rac.OBU_SEQUENCE_HEADER and damages.get(None) == 'sequence':
            payload = payload[:3]
        if obu_type in FRAME_OBUS:
            frame += 1
            damage = damages.get(frame)
            if damage == 'tiles':
                payload = payload[:len(payload) // 2]
            elif damage == 'header':
                # A show_existing_frame has a byte. An inter frame has more than four bytes in front of the last
                # of its references, a key frame is shown by its first bits.
                payload = b'' if payload[0] & 0x80 else payload[:4 if payload[0] & 0x60 else 2]
            elif damage == 'groups':
                if obu_type != rac.OBU_FRAME:
                    raise Failed('the frame has tile groups of its own')
                head = bytes([head[0] & ~0x78 | rac.OBU_FRAME_HEADER << 3]) + head[1:]
            elif damage == 'size':
                size = len(payload) + OVERSIZE
            elif damage == 'metadata':
                # METADATA_TYPE_HDR_CLL and one of its four bytes; an OBU with a size field.
                out += bytes([OBU_METADATA << 3 | 2]) + cut_tile.write_leb128(2) + b'\x01\x00'
            elif damage is not None:
                raise Failed('no such damage: %s' % damage)
            if damage in ('tiles', 'header') and len(payload) >= whole:
                raise Failed('the frame is too short for the damage "%s"' % damage)
        out += head + cut_tile.write_leb128(len(payload) if size is None else size) + payload
    if None in damages and not any(obu[0] == rac.OBU_SEQUENCE_HEADER for obu in obus):
        raise Failed('the temporal unit has no sequence header to damage')
    if any(number is not None and number > frame for number in damages):
        raise Failed('the temporal unit has %d frame headers' % (frame + 1))
    return out


def model(units, damages):
    """For every temporal unit: whether its frame comes out, and whether something was lost in it.
    damages: {temporal unit: {frame header or None: damage}}."""
    # A slot: what it holds, and whether its frame is a key frame (None: the header of that frame was not
    # read, it may be one).
    empty = (EMPTY, False)
    slots = [empty] * 8
    seq = None
    seq_bytes = None
    out = []

    def lose_all():
        # Which frame was lost is not known. A slot that never had one still names none.
        return [slot if slot == empty else (LOST, None) for slot in slots]

    for index, (_, obus) in enumerate(units):
        of_unit = damages.get(index, {})
        shown = False
        lost = False
        frame = -1
        for obu_type, head, payload in obus:
            if obu_type == rac.OBU_SEQUENCE_HEADER:
                if of_unit.get(None) == 'sequence':
                    # The rest of the temporal unit is dropped with it.
                    seq = None
                    slots = [empty] * 8
                    lost = True
                    break
                if seq is None or payload != seq_bytes:
                    slots = [empty] * 8
                seq = rac.sequence_header(payload)
                seq_bytes = payload
                continue
            if obu_type not in FRAME_OBUS:
                continue
            frame += 1
            damage = of_unit.get(frame)
            lost = lost or damage is not None
            if damage == 'size':
                slots = lose_all()
                break
            if seq is None:
                continue
            if damage == 'header':
                slots = lose_all()
                continue
            h = rac.frame_header(seq, payload, *rac.ids(head))
            if h['show_existing']:
                state, key = slots[h['slot']]
                if state == WHOLE:
                    shown = True
                    if key:
                        slots = [(WHOLE, True)] * 8
                elif state == LOST:
                    lost = True
                    if key is not False:
                        slots = [(LOST, key)] * 8
                continue
            if h['short']:
                raise Failed('frame_refs_short_signaling: which references a frame has is not worked out here')
            named = [slots[slot] for slot in h['refidx'] or ()]
            if empty in named:
                state = empty
            elif (LOST, None) in named:
                state = (LOST, None)
            else:
                whole = damage not in ('tiles', 'groups') and all(slot[0] == WHOLE for slot in named)
                state = (WHOLE if whole else LOST, h['frame_type'] == rac.KEY_FRAME)
            slots = [state if h['refresh'] & 1 << i else slot for i, slot in enumerate(slots)]
            lost = lost or state[0] == LOST
            shown = shown or bool(state[0] == WHOLE and h['show_frame'])
        out.append((shown, lost))
    return out


def whole_stream(streams, source):
    """The IVF header, the temporal units and the reference md5s of a stream of the set."""
    path = os.path.join(streams, source)
    if not os.path.isfile(path) or not os.path.isfile(path + '.md5'):
        raise Failed('%s or its .md5 is not in the stream set' % source)
    reference = rac.md5_list(path + '.md5')
    header, units = rac.units_of(path)
    if len(reference) != len(units) or not all(shown and not lost for shown, lost in model(units, {})):
        raise Failed('%s: %d temporal units, %d frames in its reference: the whole stream has to put out one '
                     'frame a temporal unit' % (source, len(units), len(reference)))
    return header, units, reference


def refused_case(streams):
    """The case of the whole stream whose decoder has no memory for a frame."""
    source, unit, frame, number, options = REFUSED
    _, units, reference = whole_stream(streams, source)
    # The header of the frame was read, and no tile of it is decoded.
    said = model(units, {unit: {frame: 'groups'}})
    name = os.path.splitext(os.path.basename(source))[0]
    case = {'name': name, 'stream': source, 'units': len(units), 'options': options, 'refused': number,
            'expected': [md5 for md5, (shown, _) in zip(reference, said) if shown],
            'errors': sum(lost for _, lost in said)}
    print('%s: no palette buffer for frame %d: %d of %d frames out, %d temporal units lose something' % (
        name, number, len(case['expected']), len(units), case['errors']))
    return case


def prepare(streams):
    """Writes the damaged streams; returns the cases: name, stream, the md5 list the decoder has to put out,
    the temporal units that lose something, further options, the frame without a palette buffer or None."""
    work = os.path.join(streams, WORK)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    cases = []
    for source, copies in CASES:
        header, units, reference = whole_stream(streams, source)
        name = os.path.splitext(os.path.basename(source))[0]
        damages = {}
        for start, copy in zip(range(0, len(copies) * len(units), len(units)), copies):
            for damage, unit, frame in copy:
                damages.setdefault(start + unit, {})[frame] = damage
        # The copies are one stream: what a copy leaves in the slots is there when the next one starts.
        copied = units * len(copies)
        said = model(copied, damages)
        for number, copy in enumerate(copies):
            part = said[number * len(units):(number + 1) * len(units)]
            print('%s: %s: %d of %d frames out, %d temporal units lose something' % (
                name, ', '.join('%s of unit %d' % (damage, unit) for damage, unit, _ in copy) or 'not damaged',
                sum(shown for shown, _ in part), len(units), sum(lost for _, lost in part)))
        damaged = '%s/%s.ivf' % (WORK, name)
        cut_tile.write_ivf(os.path.join(streams, damaged), header, [
            (index, damaged_unit(obus, damages.get(index, {}))) for index, (_, obus) in enumerate(copied)])
        cases.append({'name': name, 'stream': damaged, 'units': len(copied), 'options': '', 'refused': None,
                      'expected': [md5 for md5, (shown, _) in zip(reference * len(copies), said) if shown],
                      'errors': sum(lost for _, lost in said)})
    cases.append(refused_case(streams))
    return cases


def run_tool(args, cases, problems):
    several = args.frames_in_parse > 1
    suffix = ('-' + re.sub(r'\W+', '', args.tool_args) if args.tool_args else '') + \
        ('-frames%d' % args.frames_in_parse if several else '')
    out = os.path.join(args.out, 'tool' + suffix)
    os.makedirs(out, exist_ok=True)
    threads = '-parseframes %d -t 4' % args.frames_in_parse if several else '-t 4'
    tasks = [' '.join(('-name %s -i %s -continue_on_error -save_md5 %s/%s.md5 %s -timeout 600 %s' % (
        case['name'], case['stream'], WORK, case['name'], threads, case['options'])).split()) for case in cases]
    with open(os.path.join(args.streams, WORK, 'tool.list'), 'w', encoding='ascii') as f:
        f.write('\n'.join(tasks) + '\n')
    command = [os.path.abspath(args.tool), '-keep_going', '-list', '%s/tool.list' % WORK] + args.tool_args.split()
    try:
        done = subprocess.run(command, cwd=args.streams, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=1800)
    except subprocess.TimeoutExpired:
        raise Failed('%s did not end within 30 minutes' % args.tool)
    text = done.stdout.decode('utf-8', 'replace')
    with open(os.path.join(out, 'tool.log'), 'w', encoding='utf-8') as f:
        f.write(text)
    label = os.path.basename(args.tool) + (' ' + args.tool_args if args.tool_args else '') + \
        (' -parseframes %d' % args.frames_in_parse if several else '')
    if several and not re.search(r'^CONFIGURATION .*, frames in parse %d ' % args.frames_in_parse, text, re.M):
        problems.append('%s: no decoder of the run says that it has %d frames in parse' % (label, args.frames_in_parse))
    if DEVICE_REMOVED in text:
        problems.append('%s: a task lost the D3D12 device' % label)
    if done.returncode != 0:
        problems.append('%s: exit code %d, 0 was expected (the tasks go on behind their decode errors)' % (
            label, done.returncode))
    # A frame is refused by one task only, and its decoder says which.
    refused = [int(number) for number in
               re.findall(r'MEMORY REFUSED palette buffer of slot \d+ \(frame (\d+) ', text)]
    wanted = [case['refused'] for case in cases if case['refused'] is not None]
    if refused != wanted:
        problems.append('%s: the palette buffer was refused for the frames %s, %s were to be (-budgetshort counts '
                        'what the decoder asks)' % (label, refused, wanted))
    for case in cases:
        name = case['name']
        result = re.search(r'^RESULT stream=%s status=(\S+) .* detail="(.*)"\s*$' % re.escape(name), text, re.M)
        counted = re.search(r'CONTINUE %s: (\d+) decode errors' % re.escape(name), text)
        if not result or result.group(1) != 'nocheck' or not counted:
            problems.append('%s: %s ended as %s (%s) %s' % (
                label, name, result.group(1) if result else 'none', result.group(2) if result else '',
                '' if counted else 'without counted decode errors'))
            continue
        saved = os.path.join(args.streams, WORK, name + '.md5')
        got = rac.md5_list(saved) if os.path.isfile(saved) else []
        if os.path.isfile(saved):
            shutil.copyfile(saved, os.path.join(out, name + '.md5'))
        expected = case['expected']
        if got != expected:
            first = next((i for i, (a, b) in enumerate(zip(got, expected)) if a != b), min(len(got), len(expected)))
            # A picture that is there too often counts as well: the one of an earlier frame, shown again.
            wrong = sum((collections.Counter(got) - collections.Counter(expected)).values())
            problems.append('%s: %s: %d frames out, %d expected, at least %d wrong ones; the first that differs is '
                            'output frame %d' % (label, name, len(got), len(expected), wrong, first))
            continue
        told = re.findall(r'^CONTINUE %s: (decode error .*)$' % re.escape(name), text, re.M)
        no_palette = [line for line in told if NO_PALETTE in line]
        if len(no_palette) != (case['refused'] is not None):
            problems.append('%s: %s: %d errors tell of a frame without a palette buffer' % (
                label, name, len(no_palette)))
            continue
        other = [line for line in told if CORRUPT_FRAME not in line and line not in no_palette]
        if other:
            problems.append('%s: %s: %d errors are not that of a damaged frame; the first: %s' % (
                label, name, len(other), other[0]))
            continue
        errors = int(counted.group(1))
        if not several and errors != case['errors']:
            problems.append('%s: %s: %d decode calls returned an error, %d temporal units lost something' % (
                label, name, errors, case['errors']))
            continue
        print('%s: %s: the %d frames out of %d temporal units are the ones that do not depend on what was lost; '
              '%d decode errors' % (label, name, len(got), case['units'], errors))
    print('%s: D3D12 DEVICE REMOVALS: %d' % (label, text.count(DEVICE_REMOVED)))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n', 1)[0])
    parser.add_argument('--streams', required=True, help='the directory of the conformance streams')
    parser.add_argument('--out', required=True, help='logs and md5 lists (no stream)')
    parser.add_argument('--tool', required=True, help='rav1g-dec.exe')
    parser.add_argument('--tool-args', default='', help='further arguments for it, e.g. "-capi"')
    parser.add_argument('--frames-in-parse', type=int, default=1,
                        help='the tasks get -parseframes N: more than one frame in parse')
    args = parser.parse_args()
    os.makedirs(args.out, exist_ok=True)
    problems = []
    try:
        try:
            cases = prepare(args.streams)
            run_tool(args, cases, problems)
        finally:
            shutil.rmtree(os.path.join(args.streams, WORK), ignore_errors=True)
    except (Failed, rac.Failed, cut_tile.Bad, OSError) as error:
        print('lost_frames_check.py: %s' % error)
        return 2
    for problem in problems:
        print('FAILED %s' % problem)
    summary = 'lost_frames_check.py: %s' % (
        '%d checks failed' % len(problems) if problems else
        'every frame out is right, and the ones missing depend on what was lost')
    print(summary)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a', encoding='utf-8') as f:
            f.write('\n- %s%s\n' % (summary, ''.join('\n  - ' + problem for problem in problems)))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main())
