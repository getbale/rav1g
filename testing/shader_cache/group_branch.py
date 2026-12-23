#!/usr/bin/env python3
"""Find the branches that the console's shader compiler can take the wrong way, in the listings DXC writes.

    group_branch.py <listing>...

At a branch by a value that the whole thread group has in common (a constant of the dispatch, the number of the group) all
threads go one way. DXC moves what both ways compute in front of it. Where that is a comparison of values each thread has
of its own, between the comparison of the branch and its jump, the console's compiler has jumped by the second one
(docs/gpu-av1-decoder.md, "A branch the console's compiler takes the wrong way"). No other device does, so nothing but the
md5 of a picture from the console shows it. shaders.py refuses to build a shader that has such a branch.

What helps: a branch by a value that each thread has loaded, or computed from what it has loaded.

Not refused: a comparison made in an earlier basic block, which has to be kept in a register until the jump (the filters
have 18 such branches with a comparison of the threads in front of the jump, and the console has them right), and one of a
value from the memory of the group, which is in a register of the threads wherever it was loaded from.
"""
import re
import sys

# Shaders that have such a branch and are right on the console: its md5 lists have streams with super-resolution, with and
# without direct output (2026-12-23). After a change of one of them, run those again.
RIGHT_ON_THE_CONSOLE = {'upscaling', 'upscaling_sp_tex'}

VALUE = re.compile(r'%\d+')
DEFINITION = re.compile(r'\s+(%\d+) = (.*)')
COMPARISON = re.compile(r'[if]cmp ')
BRANCH = re.compile(r'br i1 (%\d+),')
# Where a value comes from that differs between the threads of a group: the thread's number, an atomic, the memory of a thread
# or of the group. All else is computed from other values, or loaded from where they say.
OF_A_THREAD = re.compile(r'dx\.op\.(?:flattenedThreadIdInGroup|threadIdInGroup|threadId|waveGetLaneIndex|'
                         r'waveIsFirstLane|atomic\w*)\b|^(?:load|alloca)\b|addrspace\(3\)')
OF_THE_WAVE = re.compile(r'dx\.op\.(?:waveReadLaneFirst|waveActive\w*|waveAll\w*|waveAny\w*)\b')

# The branch by which it was found, cut down, and two ways to write it that are right.
WRONG = '''define void @main() {
  %1 = call %dx.types.CBufRet.i32 @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %0, i32 4)
  %2 = extractvalue %dx.types.CBufRet.i32 %1, 0
  %3 = call i32 @dx.op.flattenedThreadIdInGroup.i32(i32 96)
  %4 = icmp eq i32 %2, 3
  %5 = icmp ult i32 %3, 8
  br i1 %4, label %6, label %8
'''
RIGHT = (WRONG.replace('%4 = icmp eq i32 %2, 3', '%4 = icmp eq i32 %3, 3'),
         WRONG.replace('%4 = icmp eq i32 %2, 3\n  %5 = icmp ult i32 %3, 8', '%5 = icmp ult i32 %3, 8\n  %4 = icmp eq i32 %2, 3'))


def find(lines):
    """The comparisons of the branches in question in the lines of a listing."""
    code = []  # (the value a line defines or None, the rest of the line)
    for line in lines:
        definition = DEFINITION.match(line)
        code.append(definition.groups() if definition else (None, line.strip()))

    of_a_thread = set()
    known = -1
    while known != len(of_a_thread):  # once more for what comes back to the head of a loop
        known = len(of_a_thread)
        for value, text in code:
            if value and value not in of_a_thread and not OF_THE_WAVE.search(text):
                if OF_A_THREAD.search(text) or not of_a_thread.isdisjoint(VALUE.findall(text)):
                    of_a_thread.add(value)

    found = []
    defined = {}  # the values of the block, with their places in it
    last_comparison = -1  # of values of the threads
    for place, (value, text) in enumerate(code):
        if value:
            defined[value] = place
            if value in of_a_thread and COMPARISON.match(text):
                last_comparison = place
        elif text.startswith(('; <label>', 'define ')):
            defined = {}
            last_comparison = -1
        else:
            branch = BRANCH.match(text)
            by = branch and branch.group(1)
            if by in defined and by not in of_a_thread and last_comparison > defined[by]:
                found.append('%s = %s' % (by, code[defined[by]][1]))
    return found


def find_in(listing):
    """find() in a file. It has to find the branch that was wrong, and not those that are right."""
    if not find(WRONG.splitlines()) or any(find(text.splitlines()) for text in RIGHT):
        raise SystemExit('group_branch.py: it does not tell a wrong branch from a right one')
    with open(listing, encoding='utf-8', errors='replace') as f:
        return find(f)


def main():
    total = 0
    for listing in sys.argv[1:]:
        for comparison in find_in(listing):
            print('%s: %s' % (listing, comparison))
            total += 1
    print('group_branch.py: %d such branches in %d listings' % (total, len(sys.argv) - 1))
    return 1 if total else 0


if __name__ == '__main__':
    sys.exit(main())
