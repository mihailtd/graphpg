-- The application's own database. Nothing in it knows about the audit.
CREATE TABLE customers (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  name text NOT NULL,
  email text NOT NULL
);

CREATE TABLE orders (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  customer_id bigint NOT NULL REFERENCES customers,
  total numeric(12, 2) NOT NULL,
  status text NOT NULL DEFAULT 'new'
);
CREATE INDEX ON orders (customer_id);

-- Whoever has a valid token
CREATE ROLE staff NOLOGIN;
GRANT SELECT, INSERT, UPDATE, DELETE ON customers, orders TO staff;

-- What graphpg logs in as. It has no rights of its own: each request runs as `staff`
CREATE ROLE shop_api LOGIN NOINHERIT PASSWORD 'shop_api';
GRANT staff TO shop_api;
