DROP INDEX scenes__managed_by_idx ON scenes;
ALTER TABLE scenes DROP COLUMN managed_by;
