"""obu2ivf_shard.py <Argon folder> <out folder> <shard> <shards>: the Argon streams (Annex B, or OBUs with their sizes) as IVF files of temporal units whose OBUs have a
size field, for rav1g-parse-check. A stream whose lengths don't add up is written as far as it goes."""
import pathlib, struct, sys


def leb128(data, at):
    value = 0
    for n in range(8):
        byte = data[at]
        value |= (byte & 0x7F) << (7 * n)
        at += 1
        if not byte & 0x80:
            break
    return value, at


def coded(value):
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        out.append(byte | (0x80 if value else 0))
        if not value:
            return bytes(out)


def with_size(obu):
    """An OBU of Annex B as one with a size field."""
    header = obu[0]
    if header & 2:
        return obu
    n = 2 if header & 4 else 1
    return bytes([header | 2]) + obu[1:n] + coded(len(obu) - n) + obu[n:]


def annexb(data):
    at = 0
    while at < len(data):
        size, at = leb128(data, at)
        end, unit = min(at + size, len(data)), bytearray()
        while at < end:
            size, at = leb128(data, at)
            frame_end = min(at + size, end)
            while at < frame_end:
                size, at = leb128(data, at)
                obu = data[at:min(at + size, frame_end)]
                at += size
                if obu:
                    unit += with_size(obu)
            at = frame_end
        at = end
        yield bytes(unit)


def low_overhead(data):
    at, begin = 0, 0
    while at < len(data):
        obu = at
        header = data[at]
        at += 2 if header & 4 else 1
        if header & 2:
            size, at = leb128(data, at)
        else:
            size = len(data) - at
        if (header >> 3) & 15 == 2 and obu > begin:
            yield data[begin:obu]
            begin = obu
        at += size
    if begin < len(data):
        yield data[begin:]


source, out, shard, shards = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
# By size, the largest first, dealt out in turns.
paths = sorted(source.glob("profile0_*/streams/*.obu"), key=lambda path: (-path.stat().st_size, str(path)))
count = 0
for path in paths[shard::shards]:
    folder = path.parent.parent.name
    split = low_overhead if "not_annexb" in folder else annexb
    units = []
    try:
        for unit in split(path.read_bytes()):
            units.append(unit)
    except IndexError:
        pass
    (out / folder).mkdir(parents=True, exist_ok=True)
    with (out / folder / f"{path.stem}.ivf").open("wb") as f:
        f.write(struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"AV01", 64, 64, 30, 1, len(units), 0))
        for n, unit in enumerate(units):
            f.write(struct.pack("<IQ", len(unit), n) + unit)
    count += 1
print(count, "of", len(paths), "streams")
