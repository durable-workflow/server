# Inputs are the barrier-wait records, the temporary runner witness, and the
# PostgreSQL log. The two outputs contain timestamps, backend IDs and labels.
FILENAME == ARGV[1] {
    if (split($0, record, "\t") == 3) lagging[record[3]] = 1
    next
}

FILENAME == ARGV[2] {
    if (split($0, record, "\t") != 2) next
    if (record[1] == "started") runner_start = record[2]
    else if (record[1] == "finished") runner_end = record[2]
    else if (record[1] == "addresses") {
        count = split(record[2], addresses, /[[:space:]]+/)
        for (i = 1; i <= count; i++) {
            if (addresses[i] ~ /^[0-9a-fA-F:.]+$/ && addresses[i] ~ /[.:]/) {
                runner_addresses[addresses[i]] = 1
                has_runner_address = 1
            }
        }
    }
    next
}

function client_source(connected, timezone, address) {
    # Leave observations at the coarse timestamp boundaries unattributed.
    # A Docker network address may be reused after its container exits.
    if (timezone != "UTC" || runner_start == "" || runner_end == "" ||
        connected <= runner_start || connected >= runner_end ||
        !has_runner_address || address == "") return "unattributed"
    return address in runner_addresses ? "rust-test-runner" : "other-client"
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
        } else if ($7 == "authenticated:") phase = "authenticated"
        else if ($7 == "authorized:") phase = "authorized"
    } else if ($5 == "LOG:" && $6 == "disconnection:") {
        phase = "disconnected"
    } else if ($5 == "FATAL:") {
        phase = /canceling authentication due to timeout/ ? "authentication_timeout" : "fatal"
    }
    if (phase != "") printf "%s %s %s\t%s\t%s\n", $1, $2, $3, pid, phase
}
