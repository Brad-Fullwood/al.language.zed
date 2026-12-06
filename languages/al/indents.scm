; Indentation rules for AL

; Braced object, section, key, enum value and block bodies.
(object_body "}"? @end) @indent
(braced_block "}"? @end) @indent

; Compound and control-flow blocks.
(begin_end_block (kw_end)? @end) @indent
(case_statement (kw_end)? @end) @indent
(case_statement (kw_else) @start (kw_end)? @end) @indent
(case_branch) @indent
(repeat_statement (kw_until)? @end) @indent

[
  (if_statement)
  (while_statement)
  (for_statement)
  (foreach_statement)
  (with_statement)
  (asserterror_statement)
  (var_section)
  (object_var_section)
] @indent

; Only IF takes an outdented ELSE. In a CASE statement the ELSE arm sits at the
; same level as the case labels (one level inside case_statement), and its body
; indents one further level via the (kw_else) @start rule above.
(if_statement (kw_else) @outdent)
