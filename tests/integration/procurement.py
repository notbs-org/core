"""Run the shortage and buyer-query fixtures as separate Procurement processes."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep
from urllib.parse import urlsplit
from uuid import UUID, uuid4

from fixture_mongo import fixture_replica_databases, fixture_replica_set
from fixture_stock_broker import restartable_exact_plan_broker
from identity_fixture import ISSUER, create_issuer, token


shortage = json.loads(Path('contracts/fixtures/stock-shortage-v1.json').read_text())
query = {'contract': 'get-draft-proposal.v1', 'shortageId': shortage['shortageId']}

with fixture_replica_set('procurement') as (uri, mongo, internal_uri):
    env = dict(os.environ, PROCUREMENT_MONGO_URI=uri, PROCUREMENT_TENANT_ID=str(uuid4()),
               PROCUREMENT_ORGANIZATION_ID=str(uuid4()))

    def run(data, environment=env, error=None):
        result = subprocess.run(['target/debug/procurement'], input=json.dumps(data),
                                env=environment, text=True, capture_output=True, timeout=60)
        if error is None:
            assert result.returncode == 0, result.stderr
            return json.loads(result.stdout)
        assert result.returncode != 0 and result.stderr.strip() == error, result.stderr

    assert run(query) is None
    covered = dict(shortage, shortageId=str(uuid4()), missingQuantity=0)
    assert run(covered) is None
    assert run(dict(query, shortageId=covered['shortageId'])) is None

    with ThreadPoolExecutor(max_workers=2) as pool:
        first, duplicate = pool.map(run, [shortage, shortage])
    assert first == duplicate == run(query) == run(shortage)
    assert UUID(first['proposalId']).version == 4
    assert first['proposalId'] != first['shortageId']
    assert first == {
        'proposalId': first['proposalId'], 'status': 'draft', 'quantity': 4,
        **{key: shortage[key] for key in ('shortageId', 'orderId', 'lineId', 'articleId', 'unit')},
    }

    conflicting = dict(shortage, missingQuantity=8)
    # Each invocation exercises a fresh client and runtime shutdown on the conflict path.
    for _ in range(100):
        run(conflicting, error='shortage reference already used with different details')
    run(dict(shortage, unit='BOX'), error='invalid Procurement input')
    run(dict(query, tenantId=env['PROCUREMENT_TENANT_ID']), error='invalid Procurement input')
    proposal_ids = {first['proposalId']}
    for scope_key in ('PROCUREMENT_TENANT_ID', 'PROCUREMENT_ORGANIZATION_ID'):
        other_scope = {**env, scope_key: str(uuid4())}
        assert run(query, other_scope) is None
        other_shortage = dict(shortage, missingQuantity=8)
        other = run(other_shortage, other_scope)
        assert other['proposalId'] not in proposal_ids
        assert other == {**first, 'proposalId': other['proposalId'], 'quantity': 8}
        assert other == run(query, other_scope) == run(other_shortage, other_scope)
        proposal_ids.add(other['proposalId'])
    assert run(query) == first
    mongo(f'''const dbp = new Mongo("{internal_uri}").getDB("procurement");
        if (dbp.drafts.countDocuments({{}}) !== 3) throw Error("expected one persisted draft per scope");''')

print('Procurement draft, traceability, no-shortage, conflicting replay and scope checks passed')

owner_tests = (
    'query::purchase_directory_tests::mongo_numbers_and_lists_issued_orders_over_http',
    'query::exact_read::tests::scoped_owner_reads_exact_orders_and_peer_sources',
)
cargo = ['cargo', 'test', '--locked', '-p', 'procurement']
ignored = subprocess.check_output([*cargo, '--', '--ignored', '--list'], text=True, timeout=120)
for owner_test in owner_tests:
    if f'{owner_test}: test' not in ignored.splitlines():
        raise RuntimeError(f'expected ignored Procurement test not found: {owner_test}')
for owner_test in owner_tests:
    with fixture_replica_set('procurement_lifecycle_test') as (uri, _, _):
        scoped_uri = urlsplit(uri)._replace(path='/procurement_lifecycle_test').geturl()
        subprocess.run(
            [*cargo, '--', '--ignored', '--exact', owner_test],
            env=dict(os.environ, PROCUREMENT_LIFECYCLE_TEST_MONGO_URI=scoped_uri),
            check=True, timeout=120,
        )

stages = (
    ('inventory', 'INVENTORY_RECEIPT_TEST_MONGO_URI',
     'material_plan::exact::saved::owner::tests::joined::exports_saved_exact_handoff_and_buy_evidence'),
    ('procurement', 'PROCUREMENT_LIFECYCLE_TEST_MONGO_URI',
     'query::exact_write::tests::mongo_claims_and_issues_exact_allocations_once'),
)
for owner, _, test in stages:
    command = ['cargo', 'test', '--locked', '-p', owner]
    ignored = subprocess.check_output([*command, '--', '--ignored', '--list'], text=True, timeout=120)
    if f'{test}: test' not in ignored.splitlines():
        raise RuntimeError(f'expected ignored exact handoff test not found: {test}')

databases = {owner: f'{owner}_exact_handoff_test' for owner, _, _ in stages}
example = json.loads(Path('contracts/proposals/examples/exact-planned-purchasing.json').read_text())
exact_tenant = example['netted']['envelope']['tenantId']
empty_org = str(uuid4())
caller_only_org = str(uuid4())


def peer_fixture(directory, tenant, organization):
    key = directory / 'peer-test.key'
    (directory / 'issuer-jwks.json').write_text(json.dumps(create_issuer(key)))
    read = 'inventory.material-plan.read'
    peer_read = 'inventory.material-plan.buy-allocation.peer-read'
    principals = {
        subject: {
            'actor_id': str(UUID(int=actor)),
            'grants': [{'tenant_id': tenant, 'organization_id': organization,
                        'permissions': permissions}],
        }
        for subject, actor, permissions in (
            ('caller', 11, [read]), ('procurement', 501, [peer_read]),
            ('wrong-peer', 502, [peer_read]), ('no-read', 503, []),
        )
    }
    for subject, permission in (('caller', read), ('procurement', peer_read)):
        principals[subject]['grants'].append({
            'tenant_id': tenant, 'organization_id': empty_org, 'permissions': [permission],
        })
    principals['caller']['grants'].append({
        'tenant_id': tenant, 'organization_id': caller_only_org, 'permissions': [read],
    })
    audience = 'inventory-allocation-peer-test'
    (directory / 'identity-policy.json').write_text(json.dumps({
        'issuer': ISSUER, 'audience': audience, 'principals': principals,
    }))
    access = {subject: f'Bearer {token(subject=subject, key=key, aud=audience)}'
              for subject in principals}
    # Separate owner policies bind the same synthetic bearer to the same actor
    # and scope. No real provider or deployed audience wiring is exercised here.
    audience = 'exact-receipt-rehearsal'
    actors = {'receiver': 504, 'receiver-no-source': 505}
    for owner, grants in (
        ('inventory', {subject: ['inventory.purchase-receipt.post'] for subject in actors}),
        ('procurement', {'receiver': ['procurement.purchase-order.receipt-source.read']}),
    ):
        (directory / f'receipt-{owner}-policy.json').write_text(json.dumps({
            'issuer': ISSUER, 'audience': audience,
            'principals': {
                subject: {'actor_id': str(UUID(int=actor)), 'grants': [
                    {'tenant_id': tenant, 'organization_id': organization,
                     'permissions': grants.get(subject, [])},
                ]}
                for subject, actor in actors.items()
            },
        }))
    access.update({subject: f'Bearer {token(subject=subject, key=key, aud=audience)}'
                   for subject in actors})
    return access


def check_owner_get(exchange, access, tenant, organization):
    event = json.loads(exchange['body'])['payload']
    order, line = event['orderId'], event['lineId']
    buy = exchange['buys'][0]
    headers = {'Authorization': access['caller'],
               'x-nabs-test-procurement': access['procurement'],
               'x-nabs-tenant': tenant, 'x-nabs-organization': organization}

    def get(status, order=order, line=line, allocation=buy, **changes):
        connection = HTTPConnection('127.0.0.1', exchange['port'], timeout=5)
        try:
            path = f'/v1/inventory/reservations/{order}/{line}/material-plan/allocations/{allocation}'
            connection.request('GET', path, headers={k: v for k, v in
                               (headers | changes).items() if v is not None})
            reply = connection.getresponse()
            assert reply.status == status, (status, reply.status)
            assert reply.getheader('Cache-Control') == 'no-store'
            body = reply.read(7 * 1024 + 1)
            if status == 200:
                assert reply.getheader('Content-Type') == 'application/json'
                assert len(body) <= 7 * 1024
            else:
                assert reply.getheader('Content-Type') == 'application/problem+json'
                assert set(json.loads(body)) == {'type', 'title', 'status'}
            return body
        finally:
            connection.close()

    first = get(200)
    evidence = json.loads(first)
    assert evidence['allocation']['plan_id'] == exchange['plan']
    assert evidence['allocation']['allocation_id'] == buy
    assert first == get(200)
    get(401, Authorization=None)
    get(403, Authorization=access['no-read'])
    get(403, **{'x-nabs-test-procurement': None})
    get(403, **{'x-nabs-test-procurement': 'Bearer invalid'})
    get(403, **{'x-nabs-test-procurement': access['wrong-peer']})
    get(403, **{'x-nabs-tenant': str(uuid4())})
    get(403, **{'x-nabs-organization': str(uuid4())})
    get(403, **{'x-nabs-organization': caller_only_org})
    get(404, **{'x-nabs-organization': empty_org})
    get(404, allocation=str(uuid4()))
    get(404, allocation=exchange['make'])
    get(404, *exchange['legacy'])
    get(503, *exchange['corrupt'], **{'x-nabs-organization': empty_org})


@contextmanager
def owner_process(command, env):
    with subprocess.Popen(command, env=env, stdin=subprocess.PIPE, start_new_session=True) as owner:
        try:
            yield owner
        finally:
            if owner.poll() is None:
                os.killpg(owner.pid, signal.SIGKILL)


def await_file(path, owner):
    deadline = monotonic() + 120
    while not path.exists():
        if owner.poll() is not None or monotonic() >= deadline:
            raise RuntimeError(f'Owner did not stage {path.name}')
        sleep(0.1)


def finish(owner, name):
    owner.stdin.close()
    if owner.wait(timeout=120) != 0:
        raise RuntimeError(f'{name} exact owner proof failed')


with TemporaryDirectory(prefix='nabs-exact-handoff-') as exchange, \
        restartable_exact_plan_broker(exact_tenant) as (broker, restart_broker), \
        fixture_replica_databases(databases) as (uris, _, _):
    exchange_file = Path(exchange, 'handoff.json')
    broker_port_file = Path(exchange, 'broker-port')
    exact_org = example['netted']['envelope']['organizationId']
    access = peer_fixture(Path(exchange), exact_tenant, exact_org)

    def set_broker_port(port):
        # Docker can reassign an automatically published port on restart.
        pending = broker_port_file.with_suffix('.tmp')
        pending.write_text(port)
        pending.replace(broker_port_file)

    def stage(spec, *roles):
        owner, uri_name, test = spec
        env = dict(os.environ)
        for _, name, _ in stages:
            env.pop(name, None)
        env[uri_name] = urlsplit(uris[owner])._replace(path=f'/{databases[owner]}').geturl()
        env['NABS_EXACT_HANDOFF_FILE'] = str(exchange_file)
        env['NABS_EXACT_BROKER_TEST_ACCESS'] = json.dumps({
            'port_file': str(broker_port_file),
            'passwords': {name: broker['passwords'][name] for name in ('provisioner', *roles)},
        })
        return ['cargo', 'test', '--locked', '-p', owner, '--', '--ignored', '--exact', test], env

    set_broker_port(broker['port'])
    inventory, inventory_env = stage(stages[0], 'inventory_exact_plan_relay', 'inventory_exact_receipt_relay')
    inventory_env.update(NABS_EXACT_TEST_EMPTY_ORG=empty_org,
                         NABS_EXACT_TEST_RECEIVER=access['receiver'],
                         NABS_EXACT_TEST_RECEIVER_NO_SOURCE=access['receiver-no-source'])
    with owner_process(inventory, inventory_env) as inventory_owner:
        await_file(exchange_file, inventory_owner)
        check_owner_get(json.loads(exchange_file.read_text()), access, exact_tenant, exact_org)
        set_broker_port(restart_broker())
        command, env = stage(stages[1], 'procurement_exact_inventory', 'procurement_exact_receipts')
        env['NABS_EXACT_TEST_CALLER'] = access['caller']
        env['NABS_EXACT_TEST_PEER'] = access['procurement']
        with owner_process(command, env) as procurement_owner:
            await_file(Path(exchange, 'receipt-owner.json'), procurement_owner)
            finish(inventory_owner, 'Inventory')
            set_broker_port(restart_broker())
            finish(procurement_owner, 'Procurement')
