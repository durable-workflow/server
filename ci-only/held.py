"""held.py IMAGE HELD SECONDS [urgent]: what HELD cancelled runs, each with one waiting activity and without a workflow worker, cost the ordinary work beside them."""
import http.client, json, statistics, subprocess, sys, threading, time
IMAGE, HELD, SECONDS = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]); URGENT = 'urgent' in sys.argv; SHORT = 'short' in sys.argv; P = 'general-srv374-held'; PORT = 18971
TOKEN, LOCAL = {}, threading.local()
def sh(*a, check=True):
    r = subprocess.run(a, capture_output=True, text=True)
    if check and r.returncode: raise SystemExit(f'{a[:6]}: {r.stdout}{r.stderr}')
    return (r.stdout + r.stderr).strip()
def api(path, body, worker=False):
    h = {'Authorization': 'Bearer dev-token', 'Content-Type': 'application/json', 'X-Namespace': 'default'}
    h.update({'X-Durable-Workflow-Protocol-Version': '1.20'} if worker else {'X-Durable-Workflow-Control-Plane-Version': '2'})
    for again in (True, False):
        c = getattr(LOCAL, 'c', None) or http.client.HTTPConnection('127.0.0.1', PORT, timeout=90); LOCAL.c = c
        try: c.request('POST', '/api' + path, json.dumps(body), h); r = c.getresponse(); return r.status, json.loads(r.read() or b'{}')
        except (http.client.RemoteDisconnected, BrokenPipeError, ConnectionResetError):
            LOCAL.c = None
            if not again: raise
def sql(q): return sh('docker', 'exec', P + '-pg', 'psql', '-U', 'dw', '-d', 'dw', '-Atc', q)
def register(w, queue, workflows, activities):
    s, b = api('/worker/register', {'worker_id': w, 'task_queue': queue, 'runtime': 'python', 'supported_workflow_types': workflows, 'supported_activity_types': activities, 'capabilities': ['cooperative_cancellation'], 'capability_manifest': {k: {'supported': False, 'minimum_protocol_version': '1.0'} for k in ('local_activities', 'worker_sessions', 'sticky_execution')}}, True)
    assert s == 201, b; TOKEN[w] = {'registration_token': b['registration_token']} if b.get('registration_token') else {}
def alive():
    """A worker that doesn't say that it's there loses its registration after a minute."""
    while True:
        time.sleep(10)
        for w, token in list(TOKEN.items()):
            s, b = api('/worker/heartbeat', {'worker_id': w, **token}, True)
            if s >= 300: print('heartbeat', w, s, str(b)[:300], flush=True)
def poll(kind, w, queue, timeout):
    s, b = api(f'/worker/{kind}-tasks/poll', {'worker_id': w, 'task_queue': queue, 'timeout_seconds': timeout, **TOKEN[w]}, True); assert s == 200, b; return b.get('task')
def flow_done(w, t, commands):
    s, b = api(f"/worker/workflow-tasks/{t['task_id']}/complete", {'lease_owner': t['lease_owner'], **TOKEN[w], 'workflow_task_attempt': t['workflow_task_attempt'], 'commands': commands}, True); assert s == 200, str(b)[:500]
NOTHING = {'codec': 'avro', 'blob': 'wwHioz3/VYAiNwwA'}
def activity(kind): return {'type': 'schedule_activity', 'activity_type': kind, 'arguments': NOTHING}
def start(id, kind, queue, **more):
    s, b = api('/workflows', {'workflow_id': id, 'workflow_type': kind, 'task_queue': queue, 'input': [], **more}); assert s in (200, 201), b
def trip(w, queue, id):
    """One ordinary run: a workflow with one activity. Returns the seconds until its worker had the activity, and in all."""
    began = time.perf_counter(); start(id, 'other', queue, **({'priority': 5} if URGENT else {}))
    t = poll('workflow', w, queue, 60); assert t, 'no first task'; flow_done(w, t, [activity('quick')]); asked = time.perf_counter()
    a = None
    while a is None: a = poll('activity', w, queue, 30)
    assert a['activity_type'] == 'quick', a; got = time.perf_counter()
    s, b = api(f"/worker/activity-tasks/{a['task_id']}/complete", {'activity_attempt_id': a['activity_attempt_id'], 'lease_owner': a['lease_owner'], **TOKEN[w], 'result': NOTHING}, True); assert s == 200, str(b)[:500]
    t = poll('workflow', w, queue, 60); assert t, 'no second task'; flow_done(w, t, [{'type': 'complete_workflow', 'result': NOTHING}])
    return got - asked, time.perf_counter() - began
def parallel(n, work):
    errors = []
    def guarded(i):
        try: work(i)
        except BaseException as e: errors.append(repr(e)[:400])
    ts = [threading.Thread(target=guarded, args=(i,)) for i in range(n)]
    for t in ts: t.start()
    for t in ts: t.join()
    if errors: raise SystemExit(f'{len(errors)} threads failed: {errors[:3]}')
SERIAL = iter(range(10**9)); LOCK = threading.Lock()
def serial():
    with LOCK: return next(SERIAL)
def phase(name, clients, queue, pollers, job=None, late=0):
    """`clients` clients, each on a queue of its own unless `queue` is given, while `pollers` workers wait on the held activities' queue.
    `job` runs from the fifth second on. With `late`, that many more workers start to ask when it has ended, or in the fifth second."""
    end = threading.Event(); waits, trips, ends, marks = [], [], [], []
    def then():
        time.sleep(5)
        if job:
            marks.append(time.perf_counter())
            try: job()
            finally: marks.append(time.perf_counter())
        if late: marks.append(time.perf_counter()); parallel(late, held)
    def held(i):
        while not end.is_set(): assert poll('activity', f'held-{i}', 'held', 2) is None, 'a held activity was handed out'
    def client(i):
        until = time.perf_counter() + SECONDS
        while time.perf_counter() < until or job and len(marks) < 2 or job and time.perf_counter() < marks[1] + 5:
            a, b = trip(f'same-{i}' if queue else f'own-{i}', queue or f'own-{i}', f'run-{serial()}'); waits.append(a); trips.append(b); ends.append(time.perf_counter())
    background = threading.Thread(target=lambda: parallel(pollers, held)); background.start(); time.sleep(3)
    sql('SELECT pg_stat_statements_reset()'); began = time.time(); origin = time.perf_counter(); cpu = usage()
    beside = threading.Thread(target=then); beside.start() if job or late else None
    parallel(clients, client); took = time.time() - began; cpu = usage() - cpu
    n = int(sql("SELECT COALESCE(SUM(calls),0) FROM pg_stat_statements WHERE query NOT ILIKE '%pg_stat_statements%'")); back = int(sql("SELECT COALESCE(SUM(calls),0) FROM pg_stat_statements WHERE query LIKE 'UPDATE workflow_tasks SET available_at=$1 WHERE id=$2 AND status=%'"))
    if 'same queue' in name or 'workers ask' in name:
        TOP.append(f'{name}, statements by their time in {took:.0f} s:\n' + sql("SELECT '  '||round(total_exec_time)||' ms run + '||round(total_plan_time)||' ms planned = '||calls||' x, planned '||plans||' x '||round(mean_plan_time::numeric,3)||' ms: '||left(regexp_replace(query,'\\s+',' ','g'),110) FROM pg_stat_statements WHERE query NOT ILIKE '%pg_stat_statements%' ORDER BY total_exec_time+total_plan_time DESC LIMIT 6"))
    end.set(); background.join()
    if job or late: beside.join()
    at = lambda v, q: statistics.quantiles(v, n=100, method='inclusive')[q - 1] * 1000 if len(v) > 1 else v[0] * 1000
    print(f"| {name} | {len(trips) / took:.1f} | {at(trips, 50):.0f} | {at(trips, 95):.0f} | {max(trips) * 1000:.0f} | {at(waits, 50):.0f} | {at(waits, 95):.0f} | {max(waits) * 1000:.0f} | {n / took:.0f} | {back / took:.0f} | {cpu / took:.2f} |", flush=True)
    if job or late:
        per = [0] * (int(took // 5) + 1)
        for at_ in ends: per[min(int((at_ - origin) // 5), len(per) - 1)] += 1
        SERIES.append(f"{name}: {'the cancellations took %.1f s; ' % (marks[1] - marks[0]) if job else ''}runs per second in each 5 s: {' '.join('%.1f' % (n / 5) for n in per[:int(took // 5)])}; the slowest run {max(trips):.1f} s")
SERIES = []; TOP = []
def one_run(size):
    """One run with `size` open activities, cancelled once: alone, and beside the ordinary clients."""
    name = f'big-{serial()}'; queue = f'queue-{name}'; register(name, queue, ['held-flow'], ['quick']); start(name, 'held-flow', queue); left = size
    while left:
        t = poll('workflow', name, queue, 30); assert t, 'no task for the big run'; n = min(left, 900); left -= n
        flow_done(name, t, [{**activity('step'), 'queue': 'idle'} for _ in range(n)] + ([activity('quick')] if left else []))
        if left:
            a = poll('activity', name, queue, 30)
            s, b = api(f"/worker/activity-tasks/{a['task_id']}/complete", {'activity_attempt_id': a['activity_attempt_id'], 'lease_owner': a['lease_owner'], **TOKEN[name], 'result': NOTHING}, True); assert s == 200, str(b)[:500]
    def cancel():
        began = time.perf_counter(); s, b = api(f'/workflows/{name}/cancel', {'cleanup_timeout_seconds': 3600}); assert s == 202, b
        SERIES.append(f'one run with {size} open activities: the request took {(time.perf_counter() - began) * 1000:.0f} ms, one statement at most {float(sql("SELECT COALESCE(MAX(max_exec_time),0) FROM pg_stat_statements WHERE query LIKE \'UPDATE workflow_tasks SET available_at%\'")):.0f} ms, statements that hold: ' + sql("SELECT COALESCE(SUM(calls),0) FROM pg_stat_statements WHERE query LIKE 'UPDATE workflow_tasks SET available_at%'"))
    return cancel
def usage():
    """CPU seconds of the database's container so far."""
    return int(next(l.split()[1] for l in sh('docker', 'exec', P + '-pg', 'cat', '/sys/fs/cgroup/cpu.stat').splitlines() if l.startswith('usage_usec'))) / 1e6
def clean():
    for n in (P, P + '-pg'): sh('docker', 'rm', '-fv', n, check=False)
    sh('docker', 'network', 'rm', P, check=False)
clean(); sh('docker', 'network', 'create', P)
try:
    sh('docker', 'run', '-d', '--name', P + '-pg', '--network', P, '--memory', '4g', '-e', 'POSTGRES_DB=dw', '-e', 'POSTGRES_USER=dw', '-e', 'POSTGRES_PASSWORD=dw', 'postgres:18', '-c', 'shared_preload_libraries=pg_stat_statements', '-c', 'pg_stat_statements.track_planning=on', *(['-c', 'plan_cache_mode=force_generic_plan'] if 'generic' in sys.argv else []))
    while subprocess.run(['docker', 'exec', P + '-pg', 'pg_isready', '-q', '-h', '127.0.0.1', '-U', 'dw']).returncode: time.sleep(.3)
    env = sum((['-e', e] for e in ('DW_AUTH_TOKEN=dev-token', 'DB_CONNECTION=pgsql', f'DB_HOST={P}-pg', 'DB_PORT=5432', 'DB_DATABASE=dw', 'DB_USERNAME=dw', 'DB_PASSWORD=dw', 'DW_V2_LIMIT_PENDING_ACTIVITIES=6000')), [])
    sh('docker', 'run', '--rm', '--network', P, '--memory', '1g', *env, IMAGE, 'schema-bootstrap')
    sh('docker', 'run', '-d', '--name', P, '--network', P, '--memory', '2g', '-p', f'127.0.0.1:{PORT}:8080', *env, IMAGE)
    for _ in range(100):
        if subprocess.run(['curl', '-fsS', '-o', '/dev/null', f'http://127.0.0.1:{PORT}/api/ready'], capture_output=True).returncode == 0: break
        time.sleep(.3)
    sql('CREATE EXTENSION pg_stat_statements')
    for i in range(8): register(f'own-{i}', f'own-{i}', ['other'], ['quick'])
    threading.Thread(target=alive, daemon=True).start()
    register('same-0', 'held', ['other'], ['quick', 'step'])
    for i in range(4): register(f'held-{i}', 'held', [], ['step'])
    print(f"\n**{HELD} runs, each with one waiting activity{', of a higher priority than the ordinary work' if URGENT else ''}**\n\n| Phase | runs/s | run p50 ms | p95 | max | activity's wait p50 ms | p95 | max | statements/s | held back/s | database CPUs |\n|---|---|---|---|---|---|---|---|---|---|---|", flush=True)
    if not SHORT: phase('nothing held, own queues', 8, None, 4)
    phase('nothing held, same queue', 1, 'held', 4)
    each = [range(i, HELD, 8) for i in range(8)]
    for i in range(8): register(f'flow-{i}', f'setup-{i}', ['held-flow'], [])
    def prepare(i):
        for k in each[i]:
            start(f'held-{k}', 'held-flow', f'setup-{i}', **({'priority': 1} if URGENT else {})); t = poll('workflow', f'flow-{i}', f'setup-{i}', 30); flow_done(f'flow-{i}', t, [{**activity('step'), 'queue': 'held', 'retry_policy': {'max_attempts': 5, 'backoff_seconds': [7200]}}])
    parallel(8, prepare)
    assert int(sql("SELECT COUNT(*) FROM workflow_tasks WHERE task_type='activity' AND status='ready' AND queue='held'")) == HELD
    phase('waiting, not cancelled, own queues', 8, None, 0)
    if 'retries' in sys.argv:
        # As after an outage: every activity has failed once and waits two hours for its next attempt.
        for i in range(8): register(f'fail-{i}', 'held', [], ['step'])
        def fail(i):
            for _ in each[i]:
                a = poll('activity', f'fail-{i}', 'held', 30)
                s, b = api(f"/worker/activity-tasks/{a['task_id']}/fail", {'activity_attempt_id': a['activity_attempt_id'], 'lease_owner': a['lease_owner'], **TOKEN[f'fail-{i}'], 'failure': {'type': 'Outage', 'message': 'down'}}, True); assert s == 200, str(b)[:500]
        parallel(8, fail)
        later = int(sql("SELECT COUNT(*) FROM workflow_tasks WHERE task_type='activity' AND status='ready' AND queue='held' AND available_at>now()+interval '1 hour'")); assert later == HELD, later
        phase('retries wait, 5 workers ask, same queue', 1, 'held', 4)
        # And a backlog elsewhere: new runs whose workers are gone.
        def more(i):
            for k in each[i]: start(f'more-{k}', 'held-flow', f'setup-{i}')
        parallel(8, more)
        for turn in ('first', 'second'): phase(f'retries wait, and new runs in other queues, 5 workers ask, same queue, {turn}', 1, 'held', 4)
        sql('ANALYZE'); phase('the same after ANALYZE, 5 workers ask, same queue', 1, 'held', 4)
        print(sql("SELECT 'the poll: '||left(regexp_replace(query,'\\s+',' ','g'),3500) FROM pg_stat_statements WHERE query LIKE 'SELECT * FROM ((SELECT t.*,r.workflow_type%' LIMIT 1"))
        print('\n' + '\n'.join(TOP)); sys.exit()
    def cancel(i):
        for k in each[i]: s, b = api(f'/workflows/held-{k}/cancel', {'cleanup_timeout_seconds': 3600}); assert s == 202, b
    phase('all cancelled in this phase, own queues', 8, None, 0, job=lambda: parallel(8, cancel))
    phase('4 workers start to ask, own queues', 8, None, 0, late=4)
    for _ in range(1 if SHORT else 2):
        phase('cancelled, no worker asks, own queues', 8, None, 0); phase('cancelled, 4 workers ask, own queues', 8, None, 4)
    phase('cancelled, 5 workers ask, same queue', 1, 'held', 4)
    for size in () if SHORT else (1, 2000, 5000):
        for alone in (True, False):
            cancel = one_run(size)
            if alone: sql('SELECT pg_stat_statements_reset()'); cancel()
            else: phase(f'one run with {size} open activities is cancelled, own queues', 8, None, 0, job=cancel)
    print('\n' + '\n'.join(SERIES + TOP))
    print('\n' + sql("SELECT calls||' x '||round(mean_exec_time::numeric,3)||' ms '||left(regexp_replace(query,'\\s+',' ','g'),140) FROM pg_stat_statements ORDER BY total_exec_time DESC LIMIT 8"))
finally:
    if sys.exc_info()[0]: print(sh('docker', 'logs', '--tail', '20', P, check=False))
    clean()
