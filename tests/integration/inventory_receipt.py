"""Run Inventory persistence proofs on disposable dependencies."""

import os
import subprocess
from urllib.parse import urlsplit
from uuid import uuid4

from fixture_mongo import fixture_replica_set


def main():
    tests = (
        'material_plan::exact::tests::scoped_owner_reads_exact_evidence_without_registering_a_route',
        'material_plan::exact::saved::owner::tests::mongo_admits_exact_plans_and_replays_allocations',
        'material_plan::exact::saved::owner::tests::mongo_legacy_stock_writes_refuse_an_unsupported_balance_version',
        'stock_admission::tests::mongo_missing_balance_admission_serializes_with_legacy_zero_allocation',
        'stock_admission::tests::mongo_refuses_pre_guard_stock_evidence',
        'material_plan::exact::saved::receiving::tests::mongo_posts_exact_receipts_with_frozen_deltas_and_atomic_replay',
        'material_plan::exact::saved::receiving::tests::mongo_exact_confirmation_competes_with_legacy_zero_allocation',
        'order_receipt::version_tests::stock_from_before_versions_is_received_allocated_and_shipped_as_the_first_release',
        'stock_correction::http::migrate::tests::migrate_existing_stock_in_pages',
    )
    cargo = ['cargo', 'test', '--locked', '-p', 'inventory']
    # Check the exact names before starting Docker: libtest succeeds if zero match.
    ignored = subprocess.check_output(
        [*cargo, '--', '--ignored', '--list'], text=True, timeout=120,
    ).splitlines()
    for test in tests:
        if f'{test}: test' not in ignored:
            raise RuntimeError(f'expected ignored Inventory test not found: {test}')
    for test in tests:
        database = f'inventory_receipt_test_{uuid4().hex}'
        with fixture_replica_set(database) as (uri, _, _):
            scoped_uri = urlsplit(uri)._replace(path=f'/{database}').geturl()
            env = dict(os.environ, INVENTORY_RECEIPT_TEST_MONGO_URI=scoped_uri)
            subprocess.run(
                [*cargo, '--', '--ignored', '--exact', test], env=env, check=True, timeout=120,
            )


if __name__ == '__main__':
    main()
