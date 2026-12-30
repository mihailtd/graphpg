CREATE ROLE app_user NOLOGIN;

-- The organization of the person who is signed in
CREATE FUNCTION my_org() RETURNS text LANGUAGE sql STABLE AS $$
  SELECT nullif(current_setting('request.jwt.claims', true), '')::jsonb
         ->> 'urn:zitadel:iam:user:resourceowner:id'
$$;

CREATE TABLE orders (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  org text NOT NULL DEFAULT my_org(),
  item text NOT NULL,
  price numeric(10, 2) NOT NULL
);

-- A person asks for a file by adding a row, and the workflow puts the links into it
CREATE TABLE order_exports (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  org text NOT NULL DEFAULT my_org(),
  download_url text,
  upload_url text
);

ALTER TABLE orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE order_exports ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON orders USING (org = my_org());
CREATE POLICY own ON order_exports USING (org = my_org());
GRANT SELECT, INSERT ON orders TO app_user;
GRANT SELECT, INSERT, UPDATE ON order_exports TO app_user;
