"""Check synthetic Preview identity isolation without starting an IdP."""

import importlib.util
import json
import os
from pathlib import Path
import tempfile
from unittest.mock import patch


def identity(supplier_quote=False):
    spec = importlib.util.spec_from_file_location('preview_identity', Path('scripts/preview-identity.py'))
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    with patch.dict(os.environ, {
        'NABS_PREVIEW_SUPPLIER_QUOTE_PROOF': str(int(supplier_quote)),
    }):
        spec.loader.exec_module(module)
    return module


def check_accounts():
    default = identity()
    assert len(set(default.USERS.values())) == len(default.USERS)
    buyer = default.identity_policy()['principals'][default.USERS['production']]
    assert not any(permission.startswith(('inventory.material-plan', 'procurement.proposal', 'procurement.approval'))
                   for permission in buyer['grants'][0]['permissions'])
    fixture = identity(supplier_quote=True)

    with tempfile.TemporaryDirectory() as directory:
        demo = Path(directory) / 'disposable-preview'
        fixture.prepare(demo)
        credentials = demo / 'credentials.json'
        policy = demo / 'identity-policy.json'
        realm = demo / 'realm/nabs-preview-realm.json'
        assert {user['id'] for user in json.loads(realm.read_text())['users']} == set(fixture.preview_accounts().values())
        originals = [(path, path.read_bytes()) for path in (credentials, policy, realm)]
        try:
            default.prepare(demo)
        except SystemExit as error:
            assert 'accounts differ' in str(error)
        else:
            raise AssertionError('an existing realm must not be changed to a different role set')
        assert all(path.read_bytes() == before for path, before in originals)


def check_supplier_quote():
    baseline = identity()
    fixture = identity(supplier_quote=True)
    issuer = "https://example.invalid"
    assert fixture.identity_policy(issuer) == baseline.identity_policy(issuer)

    original = baseline.identity_policy()['principals']
    buyer = fixture.USERS['production']
    username, steward = fixture.CATALOG_STEWARD
    expected_buyer = dict(original[buyer], grants=[fixture.grant(
        fixture.NOVA, original[buyer]['grants'][0]['permissions'] + [
            'master-data.article-pack-rule.read',
            'procurement.supplier-quote-draft.read',
            'procurement.supplier-quote-draft.write',
        ],
    )])
    expected_steward = {'actor_id': steward, 'grants': [fixture.grant(fixture.NOVA, [
        'master-data.article-pack-rule.read', 'master-data.article-pack-rule.write',
        'master-data.unit.register',
    ])]}
    with tempfile.TemporaryDirectory() as directory:
        demo = Path(directory) / 'disposable-quote-preview'
        fixture.prepare(demo)
        policy = json.loads((demo / 'identity-policy.json').read_text())
        assert policy['principals'] == original | {buyer: expected_buyer, steward: expected_steward}
        users = json.loads((demo / 'realm/nabs-preview-realm.json').read_text())['users']
        assert {user['id'] for user in users} == set(policy['principals'])
        assert [user['id'] for user in users if user['username'] == username] == [steward]


def check_scoped_demo():
    fixture = identity(supplier_quote=True)
    profile = json.loads(fixture.SCOPED_DEMO_PROFILE.read_text())
    subject = profile['actor_id']
    [grant] = profile['grants']
    permissions = grant['permissions'] + profile['platform_permissions']
    assert len(permissions) == len(set(permissions)) and all('*' not in name for name in permissions)
    ordinary = fixture.identity_policy()
    assert subject not in ordinary['principals']
    assert 'demo' not in fixture.preview_accounts()

    with tempfile.TemporaryDirectory() as directory:
        demo = Path(directory) / 'scoped-demo'
        fixture.prepare(demo, scoped_demo=True)
        policy = json.loads((demo / 'identity-policy.json').read_text())
        assert policy == {'issuer': fixture.SCOPED_DEMO_ISSUER, 'audience': fixture.AUDIENCE,
                          'principals': {subject: profile}}
        realm = json.loads((demo / f'realm/{fixture.SCOPED_DEMO_REALM}-realm.json').read_text())
        [user] = realm['users']
        assert (user['id'], user['username']) == (subject, 'demo')
        assert 'realmRoles' not in user and 'clientRoles' not in user and 'groups' not in user
        [client] = realm['clients']
        assert client['standardFlowEnabled'] and not client['directAccessGrantsEnabled']
        assert client['attributes']['pkce.code.challenge.method'] == 'S256'
        try:
            fixture.prepare(demo, scoped_demo=True)
        except SystemExit as error:
            assert 'fresh directory' in str(error)
        else:
            raise AssertionError('the Demo profile must not reuse an existing realm')
        assert fixture.identity_policy() == ordinary


if __name__ == '__main__':
    # Inert values for serialization only; this suite never starts an identity provider.
    with patch('secrets.token_urlsafe', return_value='unused-test-placeholder'):
        check_accounts()
        check_supplier_quote()
        check_scoped_demo()
