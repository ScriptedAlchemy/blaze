"""Oracles over real distv2 reports, live lease events and the server's native packs.

The telemetry contract is in README.md. Missing evidence is a failure, never a skip.
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import re
import struct

# blaze-tier record/form.rs `MAGIC` and `CFI_MAGIC`, and blaze-ladder code_records.rs `ENTRY_FORM`:
# the forms the compiler under test writes. selfcheck.py reads them from that source.
CODE_MAGIC = b"bzcode13"
CODE_CFI_MAGIC = b"bzcode14"
CODE_DIGEST_DOMAIN = "blaze-tier code record bzcode13 digest"
CODE_ROWS = (1, 1, 40, 24, 16, 16, 16, 12, 12, 8, 48, 16, 64, 40, 64, 32, 88, 32, 1)
ENTRY_FORM = 11


class Failed(Exception):
    pass


def require(ok: bool, what: str) -> None:
    if not ok:
        raise Failed(what)


def digest(value: str) -> bool:
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def jsonl(path: Path, live: bool = False) -> list[dict]:
    if not path.exists():
        return []
    raw = path.read_bytes()
    if live and not raw.endswith(b"\n"):
        raw = raw[:raw.rfind(b"\n") + 1]
    try:
        rows = [json.loads(line) for line in raw.splitlines()]
    except (ValueError, UnicodeError) as why:
        raise Failed(f"{path}: invalid JSONL evidence: {why}") from why
    require(all(isinstance(row, dict) for row in rows), f"{path}: evidence rows must be objects")
    return rows


def validate_events(events: list[dict]) -> None:
    for event in events:
        kind = event.get("event")
        require(isinstance(kind, str), "BLAZE_DIST_EVENTS: event needs its type")
        if kind in ("grant", "backend_work", "result_held", "result_accepted", "result_refused"):
            lease(event)
        if kind in ("grant", "backend_work", "result_held", "result_accepted"):
            work = event.get("work")
            require(isinstance(work, list) and all(digest(k) for k in work), f"{kind}: work must name exact WorkName digests")
            require(len(work) == len(set(work)), f"{kind}: duplicate work names")
        if kind in ("grant", "backend_work"):
            require(type(event.get("pid")) is int and event["pid"] > 0 and digest(event.get("unit_digest")),
                    f"{kind}: needs the real daemon pid and unit_digest")
        if kind == "result_held":
            require(type(event.get("pid")) is int and event["pid"] > 0 and digest(event.get("command_sha256")),
                    "result_held: needs the real daemon pid and canonical command digest")
        if kind == "result_refused":
            require(isinstance(event.get("refusal"), str), "result_refused: needs the typed refusal")
        if kind == "done":
            require(type(event.get("execution")) is int and type(event.get("attempt")) is int
                    and digest(event.get("unit_digest")) and isinstance(event.get("outcome"), str),
                    "done: needs actual unit/execution/attempt/outcome")
        if kind == "published":
            require(digest(event.get("unit_digest")) and type(event.get("execution")) is int
                    and type(event.get("attempt")) is int and isinstance(event.get("packs"), list)
                    and all(digest(p) for p in event["packs"]), "published: needs current-attempt manifest identity")


def compiled(row: dict) -> set[str]:
    """Counters must name the actual store keys; duplicate compilation cannot hide in a sum."""
    emitted = []
    for field, count in (("work_compiled_keys", "compiled_for_work"), ("tail_compiled_keys", "tail_compiled")):
        require(field in row, f"{row.get('unit')}: report needs {field}; see distv2/README.md")
        values = row[field]
        require(isinstance(values, list) and all(digest(k) for k in values), f"{field}: expected store key digests")
        require(len(values) == row[count], f"{field}: keys disagree with {count}")
        emitted.append(values)
    work, tail = emitted
    require(len(work) == len(set(work)), f"{row['unit']}: a granted template was compiled twice")
    require(not set(work).intersection(tail), f"{row['unit']}: granted work was compiled again in the tail")
    # Distinct static instances may emit identical content keys in the local tail.
    # Keep those raw emissions in the report and its counter. Only occupancy is
    # compared across daemons and against the immutable published manifest.
    require(digest(row.get("unit_digest")), f"{row['unit']}: report needs unit_digest")
    require(type(row.get("attempt")) is int, f"{row['unit']}: report needs its final attempt")
    return set(work).union(tail)


def no_duplicate_compile(rows: list[dict]) -> None:
    by_unit: dict[str, set[str]] = {}
    require(bool(rows), "no unit reports to check for duplicate compilation")
    for row in rows:
        keys = compiled(row)
        seen = by_unit.setdefault(row["unit_digest"], set())
        require(not seen.intersection(keys), f"{row['unit']}: two daemons compiled the same store key")
        seen.update(keys)


def unit_plan(path: Path) -> list[dict] | None:
    """Read one complete plan snapshot. The writer ends it with a newline."""
    try:
        raw = path.read_bytes()
    except FileNotFoundError:
        return None
    if not raw.endswith(b"\n"):
        return None
    try:
        rows = json.loads(raw)
    except (ValueError, UnicodeError) as why:
        raise Failed(f"{path}: invalid plan evidence: {why}") from why
    require(isinstance(rows, list) and all(isinstance(row, dict) for row in rows),
            f"{path}: expected a list of unit plans")
    return rows


def same_unit_plans(left: list[dict], right: list[dict]) -> None:
    """Workers with the same source and profile ask for the same ordered unit inputs."""
    def by_name(rows):
        require(all(isinstance(row.get("unit"), str) and row["unit"] for row in rows),
                "unit plans must name the crate")
        units = {row["unit"]: row for row in rows}
        require(len(units) == len(rows), "duplicate unit names in a worker report")
        return units

    a, b = by_name(left), by_name(right)
    require(bool(a) and a.keys() == b.keys(), "workers did not plan the same units")
    keys = ("unit_digest", "plan_names", "plan_inputs")
    differences = []
    for name in sorted(a):
        for row in (a[name], b[name]):
            require(digest(row.get("unit_digest")), f"{name}: report needs a unit digest")
            for key in keys[1:]:
                values = row.get(key)
                require(isinstance(values, list) and all(digest(value) for value in values),
                        f"{name}: report needs digests in {key}")
            require(bool(row["plan_inputs"]), f"{name}: plan_inputs must include its crate key")
        changed = [key for key in keys if a[name][key] != b[name][key]]
        if changed:
            differences.append(f"{name} ({', '.join(changed)})")
    require(not differences, f"workers planned different keys for the same source: {', '.join(differences)}")


def fixture_units(worker: str, rows: list[dict], *, release: bool) -> None:
    """Native release plans contain reachable code. The fixture's proc macro runs as Wasm."""
    present = {row["unit"] for row in rows}
    required = {"shapes", "mathy", "app"}
    if not release:
        required.add("pm")
    missing = required - present
    require(not missing, f"worker {worker} omitted fixture units: {', '.join(sorted(missing))}")
    require(not release or "pm" not in present, f"worker {worker} planned a native release unit for the Wasm proc macro pm")


def lease(event: dict) -> tuple:
    for name in ("execution", "attempt", "generation", "seq"):
        require(type(event.get(name)) is int and event[name] >= 0, f"{event.get('event')}: needs real lease/batch {name}")
    require(isinstance(event.get("holder"), str) and bool(event["holder"]), "lease event needs its actual holder")
    return tuple(event[name] for name in ("execution", "attempt", "holder", "generation", "seq"))


def accepted(events: list[dict], grant: dict) -> bool:
    return any(e["event"] == "result_accepted" and lease(e) == lease(grant) for e in events)


def peer_result_before_release(events: list[dict], held: dict, peer: int) -> bool:
    require(not accepted(events, held), "the held result committed before its peer's")
    other = {
        lease(event): set(event["work"])
        for event in events
        if event["event"] == "grant" and event["pid"] == peer
        and event["unit_digest"] == held["unit_digest"]
        and event["execution"] == held["execution"] and event["attempt"] == held["attempt"]
        and event["holder"] != held["holder"]
    }
    for event in events:
        if event["event"] != "result_accepted" or lease(event) not in other:
            continue
        work = set(event["work"])
        require(work <= other[lease(event)], "the peer committed work outside its grant")
        require(not work.intersection(held["work"]), "the two holders committed overlapping work")
        if work:
            return True
    return False


def recovered(events: list[dict], grant: dict, accepted_after: int = 0) -> bool:
    """Every outstanding name was committed under a replacement grant before acceptance."""
    replacements: dict[tuple, set[str]] = {}
    done = set()
    for index, event in enumerate(events):
        if (event["event"] == "grant" and event["unit_digest"] == grant["unit_digest"]
                and event["execution"] == grant["execution"]
                and (event["attempt"], event["holder"], event["generation"])
                    != (grant["attempt"], grant["holder"], grant["generation"])):
            replacements[lease(event)] = set(event["work"])
        elif index >= accepted_after and event["event"] == "result_accepted":
            allowed = replacements.get(lease(event))
            if allowed is not None:
                require(set(event["work"]) <= allowed, "accepted result names work outside its grant")
                done.update(event["work"])
    return bool(grant["work"]) and set(grant["work"]) <= done


def stale_refused(events: list[dict], grant: dict, refused_after: int = 0) -> bool:
    """Only a refusal observed after the stale holder resumes proves fencing."""
    return any(
        index >= refused_after and event["event"] == "result_refused"
        and lease(event) == lease(grant)
        and event["refusal"] in ("DeadLease", "AttemptMoved")
        for index, event in enumerate(events)
    )


def pack_values(raw: bytes) -> dict[str, tuple[int, bytes]]:
    require(raw.startswith(b"blzdpk\0\x01"), "stored pack has the wrong native header")
    at, keys, values = 8, [], {}
    while at < len(raw):
        require(at + 41 <= len(raw), "stored pack ends inside a value header")
        key = raw[at:at + 32].hex()
        keys.append(key)
        kind = raw[at + 32]
        size = int.from_bytes(raw[at + 33:at + 41], "little")
        values[key] = (kind, raw[at + 41:at + 41 + size])
        at += 41 + size
        require(at <= len(raw), "stored pack ends inside a value")
    require(keys == sorted(set(keys)), "stored pack keys are not strictly sorted")
    return values


def pack_keys(raw: bytes) -> set[str]:
    return set(pack_values(raw))


def logical_outputs(blobs: Path, names) -> dict[str, tuple[int, bytes]]:
    values = {}
    for name in names:
        require(digest(name), "publication needs native pack digests")
        target = blobs / "packs" / f"{name}.pack"
        require(target.is_file(), f"accepted publication pack {name} is missing")
        raw = target.read_bytes()
        require(hashlib.sha256(raw).hexdigest() == name, f"accepted publication pack {name} is corrupt")
        for key, value in pack_values(raw).items():
            require(key not in values or values[key] == value, f"publication disagrees under store key {key}")
            values[key] = value
    return values


def pack_keys_digest(keys: set[str]) -> str:
    """Independent PackRef.keys oracle for blaze_wire's v5 canonical CBOR digest."""
    count = len(keys)
    if count < 24:
        head = bytes([0x80 | count])
    elif count < 256:
        head = b"\x98" + bytes([count])
    elif count < 65536:
        head = b"\x99" + count.to_bytes(2, "big")
    elif count < (1 << 32):
        head = b"\x9a" + count.to_bytes(4, "big")
    else:
        head = b"\x9b" + count.to_bytes(8, "big")
    # blaze_wire::digest_of_encoded_name("blaze/dist-pack-keys", encode(&Vec<Digest>)).
    h = hashlib.sha256(b"blaze/blaze/dist-pack-keys/v5\0" + head)
    for key in sorted(keys):
        h.update(b"\x58\x20")  # canonical CBOR byte string of length 32
        h.update(bytes.fromhex(key))
    return h.hexdigest()


def manifest(blobs: Path, unit: str) -> tuple[dict[str, Path], set[str]]:
    require(digest(unit), "manifest needs the real unit digest")
    path = blobs / "manifests" / unit
    require(path.is_file(), f"unit {unit}: no actual published manifest at {path}")
    packs, keys, values = {}, set(), {}
    for line in path.read_text().splitlines():
        fields = line.split()
        require(len(fields) == 3, f"{path}: malformed native manifest line {line!r}")
        name, size, key_digest = fields
        require(digest(name) and digest(key_digest) and size.isdecimal(), f"{path}: invalid pack reference")
        target = blobs / "packs" / f"{name}.pack"
        require(target.is_file(), f"{path}: referenced pack {target} is missing")
        raw = target.read_bytes()
        require(len(raw) == int(size) and hashlib.sha256(raw).hexdigest() == name, f"{target}: stored bytes disagree with manifest")
        require(name not in packs, f"{path}: duplicate pack {name}")
        entries = pack_values(raw)
        require(pack_keys_digest(set(entries)) == key_digest,
                f"{target}: manifest PackRef.keys digest disagrees with the native pack's keys")
        for key, fingerprint in entries.items():
            previous = values.get(key)
            require(previous is None or previous == fingerprint,
                    f"{path}: immutable store key {key} has different values across published packs")
            values[key] = fingerprint
        keys.update(entries)
        packs[name] = target
    return packs, keys


def publication(blobs: Path, rows: list[dict], events: list[dict]) -> None:
    for row in rows:
        keys = compiled(row)
        packs, stored = manifest(blobs, row["unit_digest"])
        require(keys <= stored, f"{row['unit']}: compiled functions missing from actual full manifest")
        if row["source"] == "executed" and row["execution"] >= 0:
            accepted_attempt = row.get("publication_attempt")
            require(type(accepted_attempt) is int and 0 <= accepted_attempt <= row["attempt"],
                    f"{row['unit']}: report needs the actual accepting attempt")
            actual = logical_outputs(blobs, packs)
            publications = [index for index, e in enumerate(events)
                if e["event"] == "published" and e["unit_digest"] == row["unit_digest"]
                and e["execution"] == row["execution"] and e["attempt"] == accepted_attempt
                and logical_outputs(blobs, e["packs"]) == actual]
            require(bool(publications), f"{row['unit']}: no accepted full output equal to the verified cache manifest")
            done = [index for index, e in enumerate(events) if e["event"] == "done"
                    and e["unit_digest"] == row["unit_digest"] and e["execution"] == row["execution"]
                    and e["attempt"] == row["attempt"] and e["outcome"] == "Passed"]
            require(any(index > min(publications) for index in done),
                    f"{row['unit']}: Done preceded the full manifest commit or was not observed")


def cached(rows: list[dict]) -> None:
    require(bool(rows), "cold build reported no units")
    for row in rows:
        require(row["source"] == "published" and row["execution"] == -1 and not row["joined"], f"{row['unit']}: cold build scheduled work")
        require(row["grants"] == 0 and row["stored_for_work"] == 0 and not compiled(row), f"{row['unit']}: cold build did work")


def placed_verified_reach_rows(profile: Path) -> int | None:
    matches = re.findall(r"^export\s+([0-9]+) keyed rows placed from verified distributed reachability$",
                         profile.read_text(), re.MULTILINE)
    require(len(matches) <= 1, f"{profile}: duplicate verified reachability placement counters")
    return int(matches[0]) if matches else None


def verified_reach_handoff(blobs: Path, unit: str, helper: list[dict], primary: list[dict], events: list[dict],
                           profile: Path) -> None:
    from blake3 import blake3

    def final(rows: list[dict], role: str) -> dict:
        candidates = [row for row in rows if row["unit"] == unit]
        require(len(candidates) == 1, f"{role}: expected one report for final unit {unit}")
        return candidates[0]

    sent = final(helper, "helper")
    received = final(primary, "primary")
    require(sent["source"] == "executed" and sent["joined"] and sent["execution"] >= 0
            and sent.get("completed_here") is True,
            f"{unit}: helper must execute the edited final unit")
    require(received["unit_digest"] == sent["unit_digest"] and received["source"] == "published"
            and received.get("completed_here") is False,
            f"{unit}: primary must consume the helper's published final unit")
    publication(blobs, [sent], events)
    count = received.get("verified_reach_rows")
    digest_value = received.get("verified_reach_digest")
    require(type(count) is int and count > 0 and digest(digest_value),
            f"{unit}: primary did not report a verified reachability record for artifact placement")
    require(count == sent.get("verified_reach_rows") and digest_value == sent.get("verified_reach_digest"),
            f"{unit}: helper and primary placed different verified reachability records")
    packs, _ = manifest(blobs, sent["unit_digest"])
    values = logical_outputs(blobs, packs)
    domain = "blaze distributed dev reachability 1"
    unit_digest = bytes.fromhex(sent["unit_digest"])
    reach_key = blake3(unit_digest, derive_key_context=domain).hexdigest()
    require(reach_key in values, f"{unit}: helper's native packs omit the final reachability record")
    kind, value = values[reach_key]
    row_bytes = 1 + 16 + 32 + 32 + 32 + 32  # step tag, item, symbol, recipe, entry key, content identity
    require(kind == 2 and value.startswith(unit_digest) and len(value) == len(unit_digest) + count * row_bytes
            and blake3(value, derive_key_context=domain).hexdigest() == digest_value,
            f"{unit}: verified reachability disagrees with the helper's native pack bytes")
    keyed = sum(tag == 0 for tag in value[len(unit_digest)::row_bytes])
    placed = placed_verified_reach_rows(profile)
    require(keyed > 0 and placed == keyed,
            f"{unit}: primary placed {placed} verified keyed rows, helper published {keyed}")


def overlap_accepted(events: list[dict], grant: dict) -> int | None:
    """The result committed a nonempty part of this exact earlier grant."""
    token = lease(grant)
    issued = False
    for at, event in enumerate(events):
        if event["event"] == "grant" and lease(event) == token:
            require(all(event[key] == grant[key] for key in ("pid", "unit_digest", "work")),
                    "the earlier grant has conflicting execution evidence")
            issued = True
        if event["event"] == "result_accepted" and lease(event) == token:
            require(issued and set(event["work"]) <= set(grant["work"]),
                    "the earlier commit did not follow its exact issued grant")
            if event["work"]:
                return at
    return None


def overlap_publication(blobs: Path, gate: Path, row: dict, grant: dict, events: list[dict]) -> None:
    require(row["source"] == "executed" and row["joined"] and row["unit_digest"] == grant["unit_digest"]
            and row["execution"] == grant["execution"] and row["publication_attempt"] == grant["attempt"],
            "the earlier miss did not publish from the captured execution and attempt")
    committed_at = overlap_accepted(events, grant)
    require(committed_at is not None, "the earlier batch did not commit while the later body was held")
    require(any(at > committed_at and event["event"] == "published"
                and event["unit_digest"] == row["unit_digest"] and event["execution"] == row["execution"]
                and event["attempt"] == row["publication_attempt"] for at, event in enumerate(events)),
            "the earlier full publication did not follow the committed batch")
    publication(blobs, [row], events[committed_at + 1:])
    # `held_result` already checks the product-written command view against its preserved
    # carrier identity. Here read that batch's PackRefs and check the emitted keys in its bytes.
    capture = json.loads((gate / "ready.json").read_text())
    try:
        refs = capture["command"][1]["2"]["3"]
        names = [reference["0"] for reference in refs]
    except (KeyError, TypeError, IndexError) as why:
        raise Failed("the captured earlier Result has no native pack references") from why
    values = logical_outputs(blobs, names)
    require(bool(set(row["work_compiled_keys"]).intersection(values)),
            "the committed earlier batch contains no record compiled by its holder")


def no_local_emission(phase: str, output: str, *, already_compiled: int = 0) -> None:
    """The worker reports do not cover emission in the final artifact assembly walk."""
    prefix = "export stats: "
    rows = [line.removeprefix(prefix).split() for line in output.splitlines() if line.startswith(prefix)]
    require(len(rows) == 1, f"{phase} export did not report exactly one final stats line")
    for name, count in (("compiled", already_compiled), ("unkeyed", 0), ("lto", 0)):
        values = [field.removeprefix(name + "=") for field in rows[0] if field.startswith(name + "=")]
        require(values == [str(count)], f"{phase} export requires {name}={count} in final stats, saw {values}")


def held_result(gate: Path, events: list[dict], pid: int) -> dict | None:
    """Bind a product-written capture to its issued grant; readiness alone is insufficient.

    The Command JSON is Blaze's own rendering of its canonical CBOR, retained beside that
    exact CBOR and its hash. Native driver tests decode the saved CBOR and compare the real
    sent command and response. No carrier, lease or acceptance event is made by this harness.
    """
    if (gate / "error.txt").exists():
        raise Failed(f"{gate}: the product result gate failed: {(gate / 'error.txt').read_text()}")
    ready = gate / "ready.json"
    if not ready.exists():
        return None
    captured = json.loads(ready.read_text())
    require(isinstance(captured, dict) and captured.get("event") == "result_held", f"{gate}: no real result capture")
    validate_events([captured])
    require(captured["pid"] == pid, f"{gate}: the capture names another daemon")
    raw = (gate / "result.cbor").read_bytes()
    require(0 < len(raw) <= 16 << 20 and hashlib.sha256(raw).hexdigest() == captured["command_sha256"],
            f"{gate}: captured CBOR disagrees with its product-written digest")
    command = captured.get("command")
    require(isinstance(command, list) and len(command) == 2 and command[0] == 7 and raw.startswith(b"\x82\x07"),
            f"{gate}: capture must be an actual Command::Result")
    try:
        submission = command[1]
        batch = submission["2"]
        issued = batch["0"]
        actual = {"execution": issued["0"], "attempt": issued["1"], "holder": issued["2"],
                  "generation": issued["3"], "seq": batch["1"]}
        work = [item["0"] for item in batch["2"]]
        valid = (digest(submission["0"]) and submission["1"] == issued["2"]
                 and batch["4"] == [] and batch["5"] == [])
    except (KeyError, TypeError, IndexError) as why:
        raise Failed(f"{gate}: malformed actual Result view") from why
    require(valid and lease(actual) == lease(captured) and work == captured["work"] and bool(work),
            f"{gate}: captured identity/items differ from its real Result carrier")
    if not any(e["event"] == "result_held" and e["pid"] == pid and e["work"] == work and lease(e) == lease(captured)
               and e["command_sha256"] == captured["command_sha256"] for e in events):
        # The event snapshot was taken before reading ready.json. Until it includes the
        # worker's matching append, the earlier grant may also be outside that snapshot.
        return None
    matching = [e for e in events if e["event"] == "grant" and e["pid"] == pid and lease(e) == lease(captured)]
    require(bool(matching) and all(e["work"] == work for e in matching), f"{gate}: capture has no matching actual issued grant")
    grant = {**matching[-1], "capture_sha256": captured["command_sha256"]}
    require(not accepted(events, grant), f"{gate}: the gate did not hold an uncommitted result")
    return grant


def gate_answer(gate: Path, grant: dict, *, refused: bool) -> bool:
    """Require the normal Client's saved answer as well as the coordinator's event."""
    if (gate / "error.txt").exists():
        raise Failed(f"{gate}: the product result gate failed: {(gate / 'error.txt').read_text()}")
    path = gate / "answer.json"
    if not path.exists():
        return False
    require(hashlib.sha256((gate / "result.cbor").read_bytes()).hexdigest() == grant["capture_sha256"],
            f"{gate}: the captured result changed before its answer")
    view = json.loads(path.read_text())
    raw = (gate / "answer.cbor").read_bytes()
    require(isinstance(view, dict) and digest(view.get("sha256")) and hashlib.sha256(raw).hexdigest() == view["sha256"],
            f"{gate}: answer CBOR disagrees with its product-written digest")
    answer = view.get("answer")
    tag = 9 if refused else 5
    require(isinstance(answer, list) and len(answer) == 2 and answer[0] == tag and raw.startswith(bytes((0x82, tag))),
            f"{gate}: expected the normal Client's {'refusal' if refused else 'accepted Result'} answer")
    if refused:
        error = answer[1]
        require(isinstance(error, dict) and error.get("0") == 6 and isinstance(error.get("1"), str)
                and error["1"].split(": ", 1)[0] in ("dead-lease", "attempt-moved"),
                f"{gate}: the actual answer must carry DeadLease or AttemptMoved")
    return True


def main_job_content(unit: str, triple: str) -> str:
    """Wire v5 JobContent for the host fixture's unit, platform and Main namespace."""
    platform = hashlib.sha256(b"blaze/blaze/dist-platform/v5\0" + triple.encode()).digest()
    cbor = b"\xa3\x00\x58\x20" + bytes.fromhex(unit) + b"\x01\x58\x20" + platform + b"\x02\x82\x00\xf6"
    return hashlib.sha256(b"blaze/JobContent/v5\0" + cbor).hexdigest()


def wire_work(unit: str, stable: bytes) -> str:
    """Wire v5 WorkKey::Item with the fixed unit, stable recipe and empty environment."""
    cbor = b"\x82\x00\xa3\x00\x58\x20" + bytes.fromhex(unit) + b"\x01\x58\x20" + stable + b"\x02\x58\x20" + bytes(32)
    return hashlib.sha256(b"blaze/WorkName/v5\0" + cbor).hexdigest()


# The walk a `--reach-dump` file's program was placed from (crates/blaze-cli/src/reach_dump.rs):
# a distributed export's placement, a local export's own walk, a release export's source walk.
FINAL_WALKS = ("placement", "solo", "release")


def reach_walks(path: Path) -> dict[str, list[dict]]:
    """A `--reach-dump` file's rows by the walk that wrote them, in file order."""
    walks: dict[str, list[dict]] = {}
    for line in path.read_text().splitlines():
        row = json.loads(line)
        walks.setdefault(row["walk"], []).append(row)
    return walks


def reach_diff(left: Path, right: Path, limit: int = 20) -> list[str]:
    """Why two exports' programs differ, from their `--reach-dump` files: the rows of the final
    walk only one reached, the rows both reached under another recipe or content, and every
    recipe either file holds under two contents (two values under one key, rule 21)."""
    walks = [reach_walks(left), reach_walks(right)]
    finals = []
    for path, by_walk in zip((left, right), walks):
        label = next((name for name in FINAL_WALKS if name in by_walk), None)
        if label is None:
            return [f"{path.name}: no final walk among {sorted(by_walk)}"]
        finals.append((label, {row["symbol"]: row for row in by_walk[label]}))
    (left_label, left_rows), (right_label, right_rows) = finals

    def shown(row: dict, rows: dict) -> str:
        declarer = row["declarer"]
        by = next((r for r in rows.values() if r["row"] == declarer), None) if declarer >= 0 else None
        reached = f" <- {by['shown'] or by['tabled']}" if by else " (root)"
        return (f"{row['kind']} {row['shown'] or row['tabled']} symbol {row['symbol'][:16]} "
                f"name {row['name'][:48]} {row['how']}{reached}")

    lines = [f"reach: {left.name} [{left_label}] {len(left_rows)} rows, {right.name} [{right_label}] {len(right_rows)} rows"]
    only_left = [row for symbol, row in left_rows.items() if symbol not in right_rows]
    only_right = [row for symbol, row in right_rows.items() if symbol not in left_rows]
    recipe = [(row, right_rows[symbol]) for symbol, row in left_rows.items()
              if symbol in right_rows and row["recipe"] != right_rows[symbol]["recipe"]]
    content = [(row, right_rows[symbol]) for symbol, row in left_rows.items()
               if symbol in right_rows and row["recipe"] == right_rows[symbol]["recipe"]
               and row["content"] != right_rows[symbol]["content"]]
    contents: dict[str, set[str]] = {}
    for by_walk in walks:
        for rows in by_walk.values():
            for row in rows:
                if row["recipe"] and row["content"]:
                    contents.setdefault(row["recipe"], set()).add(row["content"])
    two = sorted(recipe_key for recipe_key, seen in contents.items() if len(seen) > 1)
    lines.append(f"reach: only {left.name}: {len(only_left)}; only {right.name}: {len(only_right)}; "
                 f"other recipe: {len(recipe)}; one recipe, other content: {len(content)}; "
                 f"recipes with two contents in either file: {len(two)}")
    lines += [f"reach: only {left.name}: {shown(row, left_rows)}" for row in only_left[:limit]]
    lines += [f"reach: only {right.name}: {shown(row, right_rows)}" for row in only_right[:limit]]
    lines += [f"reach: other recipe: {shown(a, left_rows)} | {a['recipe'][:16]} vs {b['recipe'][:16]}" for a, b in recipe[:limit]]
    lines += [f"reach: other content: {shown(a, left_rows)} | {a['content'][:16]} vs {b['content'][:16]}" for a, b in content[:limit]]
    lines += [f"reach: two contents under recipe {key[:16]}: {sorted(contents[key])}" for key in two[:limit]]
    return lines


def machine_record(raw: bytes) -> bool:
    """Check the tier record header, section extents, optional CFI and closing digest."""
    from blake3 import blake3

    if len(raw) < 104 + 32 or raw[:8] not in (CODE_MAGIC, CODE_CFI_MAGIC):
        return False
    counts = struct.unpack_from("<19I", raw, 16)
    flags, code_align, relro_align, spare, cfi = struct.unpack_from("<IBBHI", raw, 92)
    if flags not in (0, 1) or spare or not 4 <= code_align <= 12 or not 3 <= relro_align <= 12:
        return False
    code = counts[0]
    start = 104 + sum((count * width + 7) & ~7 for count, width in zip(counts, CODE_ROWS, strict=True))
    if not code or (not flags and code % 4) or start + ((cfi + 7) & ~7) + 32 != len(raw):
        return False
    if blake3(raw[:-32], derive_key_context=CODE_DIGEST_DOMAIN).digest() != raw[-32:]:
        return False
    if raw[:8] == CODE_MAGIC:
        return cfi == 0
    if flags or counts[9] or raw[12:16] != bytes(4) or not 12 <= cfi <= 65536:
        return False
    extent, initial, align, factor, lsda, spare = struct.unpack_from("<IIBbBB", raw, start)
    return (0 < extent <= code and extent % 4 == 0 and initial <= cfi - 12 and align in (1, 4)
            and factor in (-4, -8) and lsda in (0, 1) and spare == 0 and not any(raw[start + cfi:-32]))


def backend_outputs(event: dict, values: dict[str, tuple[int, bytes]]) -> dict[str, set[str]]:
    """Recover the emitting grant and role independently from its accepted stored values."""
    from blake3 import blake3

    unit = event["unit_digest"]
    work = set(event["work"])
    actual = set(event["compiled_keys"])
    require(len(actual) == len(event["compiled_keys"]) and actual <= values.keys(), "duplicate or unpublished backend output")
    native = event.get("native_outputs")
    require(isinstance(native, list), "backend_work needs native output receipts")
    content_domain = "blaze-ladder code entry content 1"
    receipts: set[str] = set()
    groups: dict[str, list[tuple[int, bytes, bytes]]] = {}
    roles: dict[str, set[str]] = {"release_keys": set(), "folded_keys": set()}
    for triple in native:
        require(isinstance(triple, list) and len(triple) == 3 and all(digest(key) for key in triple),
                "native output must name the work, receipt and machine content")
        issued, key, content = triple
        require(issued in work and key in actual and key not in receipts, "native receipt repeated or outside emitted grant")
        receipts.add(key)
        kind, written = values[key]
        require(kind == 0 and len(written) == 105 and written[:8] == b"bznout01"
                and blake3(written, derive_key_context=content_domain).hexdigest() == key, f"invalid native receipt {key}")
        role, recipe, symbol = written[8], written[9:41], written[41:73]
        binding = blake3(recipe, derive_key_context="blaze-ladder backend output binding 2").hexdigest()
        require(values.get(binding) == (0, bytes.fromhex(key)), f"native recipe does not bind receipt {key}")
        require(content == written[73:].hex() and content in values, f"receipt {key} lacks its named machine output")
        kind, record = values[content]
        require(kind == 0 and machine_record(record) and blake3(record, derive_key_context=content_domain).hexdigest() == content,
                f"receipt {key} has invalid machine content {content}")
        require(role in (0, 1, 2, 3), f"unknown native receipt role {role}")
        groups.setdefault(issued, []).append((role, recipe, symbol))
        if role:
            roles["release_keys" if role == 1 else "folded_keys"].add(key)
    for issued, outputs in groups.items():
        if len(outputs) == 1 and outputs[0][0] in (0, 1):
            stable = outputs[0][1]
        else:
            bodies = [recipe for role, recipe, symbol in outputs if role == 2 and recipe == symbol]
            members = sorted((symbol, recipe) for role, recipe, symbol in outputs if role == 3)
            require(len(bodies) == 1 and len(members) >= 2 and len(members) + 1 == len(outputs)
                    and len({symbol for _, _, symbol in outputs}) == len(outputs)
                    and len({recipe for _, recipe, _ in outputs}) == len(outputs), f"incomplete native fold {issued}")
            rows = b"".join(symbol + recipe for symbol, recipe in members)
            stable = blake3(bodies[0] + len(members).to_bytes(8, "little") + rows,
                            derive_key_context="blaze-ladder folded grant 1").digest()
        require(wire_work(unit, stable) == issued, f"receipt outputs belong to a different grant than {issued}")
    for key in actual - receipts:
        kind, record = values[key]
        require(not (kind == 0 and record.startswith(b"bznout01")), f"missing native receipt evidence for {key}")
    return roles


def release_fold(blobs: Path, rows: list[dict], events: list[dict]) -> None:
    """Verify backend output records against the grants and the accepted full manifests."""
    holders: dict[str, dict[tuple, set[int]]] = {"release_keys": {}, "folded_keys": {}}
    records = {}
    credited: dict[tuple, set[str]] = {}
    emitted = [event for event in events if event.get("event") == "backend_work"]
    require(bool(emitted), "release/fold acceptance needs backend_work emission evidence")
    validate_events(events)
    accepted_work = {(lease(e), frozenset(e["work"])) for e in events if e["event"] == "result_accepted"}
    for event in emitted:
        actual = event.get("compiled_keys")
        require(isinstance(actual, list) and all(digest(key) for key in actual), "backend_work needs raw emitted store keys")
        matching = [grant for grant in events if grant.get("event") == "grant"
                    and grant["pid"] == event.get("pid") and grant["unit_digest"] == event.get("unit_digest")
                    and lease(grant) == lease(event) and set(grant["work"]) == set(event["work"])
                    and (lease(grant), frozenset(grant["work"])) in accepted_work]
        if not matching:
            continue  # A failed/stale attempt cannot supply successful emission evidence.
        unit = event["unit_digest"]
        identity = (unit, event["execution"], event["attempt"])
        reports = [row for row in rows if (row["unit_digest"], row["execution"], row["attempt"]) == identity]
        reported = {key for row in reports for key in row["work_compiled_keys"]}
        require(set(actual) <= reported, "backend emission was absent from final work reports")
        seen = credited.setdefault(identity, set())
        require(seen.isdisjoint(actual), "a backend output was credited twice")
        seen.update(actual)
        if unit not in records:
            packs, _ = manifest(blobs, unit)
            records[unit] = logical_outputs(blobs, packs)
        roles = backend_outputs(event, records[unit])
        for kind in holders:
            keys = event.get(kind)
            require(isinstance(keys, list) and all(digest(key) for key in keys)
                    and len(keys) == len(roles[kind]) and set(keys) == roles[kind],
                    f"{kind} disagrees with the accepted output roles")
            if keys:
                holders[kind].setdefault(identity, set()).add(event["pid"])
    for kind, units in holders.items():
        require(any(len(pids) >= 2 for pids in units.values()),
                f"two real holders must emit {kind} in one successful unit/execution/attempt")
