# Check a complete multi-suite Blaze JSON report from --run-all. A stored pass,
# a test list or child output cannot stand in for a fresh verdict.
def cases: split("\n") | map(select(length > 0));
def ran:
  .outcome == "passed" and .ran_because == "run_all" and
  has("basis") and .basis == null and has("failure") and .failure == null;
def valid_test:
  (.test | type == "string" and test("^[0-9a-f]{64}$")) and
  (.path | type == "string" and test("^[^/]+/[^/]+/[^/]+$")) and
  (ran or ((.outcome == "ignored" or .outcome == "bench") and
           .ran_because == null and .basis == null and .failure == null));

# The upstream bootstrap writes its version before the first JSON line.
[inputs | if input_line_number == 1 and test("^blaze [^ ]+ \\(.*src-[0-9a-f]{8}, [^()]+\\)$")
          then empty else fromjson end] |
(($required | cases) + ($extra | cases)) as $wanted |
map(select(.event == "summary")) as $summaries |
map(select(.event == "test")) as $tests |
($tests | map(select(ran))) as $passes |
if ($wanted | length) == 0 or ($summaries | length) != 1 then
  error("expected named controls and one Blaze test summary")
elif any($tests[]; valid_test | not) or ($tests | unique_by(.test) | length) != ($tests | length) then
  error("invalid or duplicate test outcome")
elif any(.[]; .event == "failed" or .event == "flaky" or .event == "not_run" or
              .event == "doctest_failed" or .event == "doctest_not_run" or
              (.event == "doctest_summary" and .ok != true) or
              (.errors // 0) != 0 or (.failures // 0) != 0 or (.not_checked // []) != []) or
     ($summaries[0] | .result != "ok" or .ran != ($passes | length) or .passed != .ran or
      .ignored != ($tests | map(select(.outcome == "ignored")) | length) or
      .benches != ($tests | map(select(.outcome == "bench")) | length) or
      .failed != 0 or .reused != 0 or .filtered_out != 0 or .flaky != 0 or
      (.not_built // 0) != 0 or (.not_served // 0) != 0 or (.check_errors // 0) != 0) then
  error("Blaze test execution is incomplete or disagrees with the summary")
else
  [$passes[] | .path | split("/")[2]] as $paths |
  [$wanted[] as $name | select(any($paths[]; . == $name or endswith("::" + $name)) | not) | $name] as $missing |
  if ($missing | length) != 0 then error("missing executed controls: \($missing | join(", "))")
  else {executed: ($passes | length), required_controls: ($wanted | length)} end
end
