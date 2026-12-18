; JavaScript / JSX boundary decorators and I/O calls (100% consumed captures)
(decorator) @boundary.decorator

(call_expression
  function: (identifier) @io.fn
  arguments: (arguments) @io.args) @io.call

(call_expression
  function: (member_expression
    object: (_) @io.obj
    property: (property_identifier) @io.prop)
  arguments: (arguments) @io.args) @io.call
