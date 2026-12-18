; Java boundary annotations and deserialization calls (100% consumed captures)
(marker_annotation
  name: (_) @ann.name) @ann.node

(annotation
  name: (_) @ann.name) @ann.node

(method_invocation
  name: (identifier) @io.prop
  arguments: (argument_list) @io.args) @io.call
