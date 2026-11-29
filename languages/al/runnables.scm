; Runnable detection for AL
; AUTO-GENERATED - do not edit manually
;
; One run button per test procedure. The pattern spans the codeunit so the
; task gets the codeunit id and the procedure name: Zed exposes the captures
; @codeunit and @method as $ZED_CUSTOM_codeunit and $ZED_CUSTOM_method.
; Captures that start with an underscore are not exposed. AL attribute names
; are case insensitive, so the attribute match is too.

; [Test] procedures
(object_declaration
  kind: (kw_codeunit)
  id: (integer) @codeunit
  body: (object_body
    (procedure_declaration
      (attribute
        name: (identifier) @_attr
        (#match? @_attr "(?i)^test$"))
      name: (name [(identifier) (quoted_identifier)] @run @method)))
  (#set! tag "al-test"))

; [TestPermissions(...)] procedures
(object_declaration
  kind: (kw_codeunit)
  id: (integer) @codeunit
  body: (object_body
    (procedure_declaration
      (attribute
        name: (identifier) @_attr
        (#match? @_attr "(?i)^testpermissions$"))
      name: (name [(identifier) (quoted_identifier)] @run @method)))
  (#set! tag "al-test"))

; [HandlerFunctions('...')] procedures
(object_declaration
  kind: (kw_codeunit)
  id: (integer) @codeunit
  body: (object_body
    (procedure_declaration
      (attribute
        name: (identifier) @_attr
        (#match? @_attr "(?i)^handlerfunctions$"))
      name: (name [(identifier) (quoted_identifier)] @run @method)))
  (#set! tag "al-test"))
