DROP TABLE rebalance_state;
DROP TABLE move_abandons;
ALTER TABLE assignments DROP COLUMN abandonable;
ALTER TABLE assignments DROP COLUMN cause;
