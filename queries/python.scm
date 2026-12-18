; Python boundary decorators and I/O calls (100% consumed captures)
(decorator) @boundary.decorator

(call
  function: (identifier) @io.fn
  arguments: (argument_list) @io.args) @io.call

(call
  function: (attribute
    object: (identifier) @io.obj
    attribute: (identifier) @io.prop)
  arguments: (argument_list) @io.args) @io.call
