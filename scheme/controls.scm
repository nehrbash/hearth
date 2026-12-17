(define-module (controls)
  ;; Loading (theme) installs woodland for the panels that predate (hearth theme).
  #:use-module (theme)
  #:use-module (hearth controls)
  #:re-export (control-button! control-gap control-padding control-font
               scene-button-nodes control-key-activate?
               layout-row layout-column layout-scroll layout-text layout-fill layout-button
               layout-image with-scroll))
