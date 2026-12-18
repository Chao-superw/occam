; Rust boundary attributes and I/O calls (100% consumed captures)
(attribute_item) @attr.item

(call_expression
  function: (scoped_identifier) @io.scoped
  arguments: (arguments) @io.args) @io.call
