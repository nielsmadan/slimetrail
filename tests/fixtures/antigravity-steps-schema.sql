CREATE TABLE steps(
 idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, has_subtrajectory NUMERIC,
 metadata BLOB, error_details BLOB, permissions BLOB, task_details BLOB,
 render_info BLOB, step_payload BLOB, step_format INTEGER
);
CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB);
