"""Run Inventory persistence proofs on disposable dependencies."""

import os
import subprocess
from urllib.parse import urlsplit
from uuid import uuid4

from fixture_mongo import fixture_replica_set


def main():
    tests = (
        'stock_admission::tests::mongo_missing_balance_admission_serializes_with_legacy_zero_allocation',
        'stock_admission::tests::mongo_refuses_pre_guard_stock_evidence',
        'warehouse::one_stock_tests::older_stock_joins_once_and_loses_nothing',
        'warehouse::one_stock_tests::concurrent_changes_keep_locations_and_pool_in_line',
        'warehouse::one_stock_tests::a_built_machine_reaches_the_order_that_names_the_article',
        'warehouse::one_stock_tests::a_booking_is_listed_with_its_shelf_move',
        'warehouse::one_stock_tests::a_popular_article_serves_the_earliest_delivery_date_first',
        'warehouse::one_stock_tests::a_large_shop_sees_every_article_on_its_shelves',
        'warehouse::one_stock_tests::the_newest_count_is_listed_first',
        'warehouse::one_stock_tests::cable_is_received_reserved_and_used_in_metres',
        'warehouse::one_stock_tests::cable_is_held_moved_and_counted_in_metres',
        'warehouse::one_stock_tests::a_build_to_stock_takes_metres_and_pieces',
        'assembly::tests::mongo_automatic_serial_numbers_skip_the_ones_in_use',
        'assembly::tests::mongo_a_machine_is_finished_without_its_line_and_before_its_last_part',
        'warehouse::one_stock_tests::a_piece_reported_too_many_is_taken_back_as_if_it_never_was',
        'warehouse::one_stock_tests::a_taken_back_piece_returns_only_the_parts_it_had',
        'warehouse::one_stock_tests::a_taken_back_machine_keeps_its_number_and_a_cancelled_order_stays_as_it_is',
        'warehouse::store::tests::a_company_has_its_first_warehouse_without_creating_one',
        'order_receipt::version_tests::stock_from_before_versions_is_received_allocated_and_shipped_as_the_first_release',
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
