-- The attribute definitions the user made on top of the defaults (which are
-- compiled into the SDK, never stored), materialized from the changelog's
-- encrypted `AttributeDefined`/`AttributeRemoved` events: the server never
-- sees them in clear. One definition per name, a name being snake_case.
CREATE TABLE custom_attributes (
    name TEXT PRIMARY KEY NOT NULL,
    type TEXT NOT NULL CHECK (
        type IN ('string', 'integer', 'float', 'boolean', 'date', 'amount', 'select')
    ),
    description TEXT NOT NULL
);
