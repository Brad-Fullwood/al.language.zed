; Runnable detection for AL
; AUTO-GENERATED - do not edit manually
;
; One run button per test procedure, that is a procedure of a codeunit with a
; [Test] attribute. Other attributes beside it, such as [HandlerFunctions] or
; [TestPermissions], do not add a second match. The pattern spans the codeunit
; so the task gets the codeunit id and the procedure name: Zed exposes the
; captures @codeunit and @method as $ZED_CUSTOM_codeunit and
; $ZED_CUSTOM_method. Captures that start with an underscore are not exposed.
; AL attribute names are case insensitive, so the attribute match is too.
;
; Only the numeric id enters the shell command. The task passes the method
; through its environment, preserving the complete AL source spelling.

(object_declaration
  kind: (kw_codeunit)
  id: (integer) @codeunit
  body: (object_body
    (procedure_declaration
      (attribute
        name: (identifier) @_attr
        (#match? @_attr "(?i)^test$"))
      name: (name [(identifier) (quoted_identifier)] @run @method)))
  (#match? @codeunit "^[0-9]+$")
  (#set! tag "al-test"))
