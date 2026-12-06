# Inputs are barrier waits, the runner witness, runner phase intervals and the
# PostgreSQL log. The outputs contain timestamps, backend IDs and fixed labels.
BEGIN {
    print "time_utc\tbackend_pid\ttrace_available\tactive_phases\tactive_intervals\tincomplete_intervals" > phases
}

FILENAME == ARGV[1] {
    if (split($0, record, "\t") == 3) lagging[record[3]] = 1
    next
}

FILENAME == ARGV[2] {
    if (split($0, record, "\t") != 2) next
    if (record[1] == "started") runner_start = record[2]
    else if (record[1] == "finished") runner_end = record[2]
    else if (record[1] == "execution_started") execution_start = record[2]
    else if (record[1] == "direct_address" && valid_address(record[2])) direct_address = record[2]
    else if (record[1] == "runtime_address" && valid_address(record[2])) runtime_address = record[2]
    else if (record[1] == "addresses") {
        count = split(record[2], addresses, /[[:space:]]+/)
        for (i = 1; i <= count; i++) {
            if (valid_address(addresses[i])) {
                runner_addresses[addresses[i]] = 1
                has_runner_address = 1
            }
        }
    }
    next
}

FILENAME == ARGV[3] {
    if (split($0, record, "\t") != 4 || record[2] !~ /^[0-9]+$/ ||
        record[3] !~ /^(create|open-runtime|explicit-drop|teardown)$/) next
    id = record[2]
    if (record[4] == "start") {
        phase_start[id] = record[1]
        operation[id] = record[3]
        has_phases = 1
    } else if (record[4] == "finish" && operation[id] == record[3]) {
        phase_finish[id] = record[1]
    }
    next
}

function valid_address(address) {
    return address ~ /^[0-9a-fA-F:.]+$/ && address ~ /[.:]/
}

function client_source(connected, timezone, address, has_routes) {
    # Leave observations at the coarse timestamp boundaries unattributed.
    # A Docker network address may be reused after its container exits.
    if (timezone != "UTC" || runner_start == "" || runner_end == "" ||
        connected <= runner_start || connected >= runner_end ||
        address == "") return "unattributed"
    has_routes = direct_address != "" && runtime_address != "" && direct_address != runtime_address
    if (has_routes) {
        if (address != direct_address && address != runtime_address) return "other-client"
        # The qualification binary uses the direct network for both workloads.
        if (execution_start == "" || connected <= execution_start) return "rust-test-runner"
        return address == direct_address ? "direct-test-route" : "runtime-route"
    }
    if (!has_runner_address) return "unattributed"
    return address in runner_addresses ? "rust-test-runner" : "other-client"
}

function record_active_phases(connected, backend_id, id, active, incomplete, labels) {
    # A connection can overlap several integration tests. Report the candidates
    # without inferring which operation made the connection.
    active = incomplete = 0
    delete active_operation
    for (id in phase_start) {
        if (connected <= phase_start[id]) continue
        if (!(id in phase_finish)) {
            incomplete++
            continue
        }
        if (connected >= phase_finish[id]) continue
        active_operation[operation[id]] = 1
        active++
    }
    labels = (active_operation["create"] ? "create " : "") \
        (active_operation["open-runtime"] ? "open-runtime " : "") \
        (active_operation["explicit-drop"] ? "explicit-drop " : "") \
        (active_operation["teardown"] ? "teardown " : "")
    sub(/ $/, "", labels)
    printf "%s\t%s\t%s\t%s\t%d\t%d\n", connected, backend_id, has_phases ? "yes" : "no", labels, active, incomplete > phases
}

$1 ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/ &&
$2 ~ /^[0-9:.]+$/ && $3 ~ /^[-+A-Za-z0-9:]+$/ && $4 ~ /^\[[0-9]+\]$/ {
    pid = substr($4, 2, length($4) - 2)
    if (!(pid in lagging)) next

    phase = ""
    if ($5 == "LOG:" && $6 == "connection") {
        if ($7 == "received:") {
            phase = "received"
            address = $8 ~ /^host=/ ? substr($8, 6) : ""
            source = client_source($1 " " substr($2, 1, 8), $3, address)
            printf "%s %s %s\t%s\t%s\n", $1, $2, $3, pid, source > sources
            if (source == "rust-test-runner" || source == "direct-test-route" || source == "runtime-route") {
                record_active_phases($1 " " $2, pid)
            }
        } else if ($7 == "authenticated:") phase = "authenticated"
        else if ($7 == "authorized:") phase = "authorized"
    } else if ($5 == "LOG:" && $6 == "disconnection:") {
        phase = "disconnected"
    } else if ($5 == "FATAL:") {
        phase = /canceling authentication due to timeout/ ? "authentication_timeout" : "fatal"
    }
    if (phase != "") printf "%s %s %s\t%s\t%s\n", $1, $2, $3, pid, phase
}
