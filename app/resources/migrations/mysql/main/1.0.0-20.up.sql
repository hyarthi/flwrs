-- Scenes kept by something outside (a Kubernetes operator, a script), by its
-- name for them, e.g. "kubernetes:apps/orders": only it may change them.
ALTER TABLE scenes ADD COLUMN managed_by VARCHAR(400);
CREATE UNIQUE INDEX scenes__managed_by_idx ON scenes (managed_by);
