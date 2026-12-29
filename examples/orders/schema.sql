-- A small shop: customers, products, and orders with their lines.
CREATE TABLE customers (
  id    integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  code  text NOT NULL UNIQUE,
  name  text NOT NULL,
  email text NOT NULL
);

CREATE TABLE products (
  id   integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  sku  text NOT NULL UNIQUE,
  name text NOT NULL
);

CREATE TABLE orders (
  id          integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  reference   text NOT NULL UNIQUE,
  status      text NOT NULL DEFAULT 'new' CHECK (status IN ('new', 'confirmed', 'cancelled')),
  total       double precision NOT NULL,
  customer_id integer NOT NULL REFERENCES customers
);

CREATE TABLE order_lines (
  order_id    integer NOT NULL REFERENCES orders ON DELETE CASCADE,
  position    integer NOT NULL,
  product_id  integer NOT NULL REFERENCES products,
  quantity    integer NOT NULL,
  price       double precision NOT NULL,
  PRIMARY KEY (order_id, position)
);

CREATE INDEX ON orders (customer_id);
CREATE INDEX ON order_lines (product_id);

-- Every new order starts a run of the workflow `order_approval`, in the transaction that saves the order.
CREATE FUNCTION start_order_approval() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM graphpg_worker.enqueue(
    p_queue           => 'orders',
    p_target          => 'order_approval',
    p_payload         => jsonb_build_object('reference', NEW.reference),
    p_idempotency_key => 'approval:' || NEW.reference
  );
  RETURN NULL;
END $$;

CREATE TRIGGER order_placed AFTER INSERT ON orders
  FOR EACH ROW EXECUTE FUNCTION start_order_approval();
