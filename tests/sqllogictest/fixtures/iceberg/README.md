The two Parquet files are the two-row inputs from the Iceberg interop regression. Each SQLLogicTest run writes its own Iceberg manifests and a position delete for row zero, then installs the physical file and applies the logical payload type in read-schemas.json.

* nested.parquet contains old_payload (field ID 1) and a UTF-8 JSON column (ID 13). The surviving row has both an obsolete new_name = 200 (ID 5) and old_name = 9 (ID 2). The evolved schema reuses ID 2, renames nested list and map children, and adds a default. The added schema keeps only a new nullable child.
* variant.parquet stores native VARIANT metadata and value bytes. Its surviving row lists keys a,b in lexical order and stores their values in reverse order.

The original fixture encoders are in commit 363ecf9, in the nested_root_identity_survives_rename_and_position_deletes test in crates/brisk-io/tests/it/iceberg_interop.rs. The expected query results are in ../../iceberg_parquet.slt.
