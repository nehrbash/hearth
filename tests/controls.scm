(use-modules (controls) (srfi srfi-64))

(test-begin "controls")
(test-assert "Return activates" (control-key-activate? '((event . "keypress") (name . "Return"))))
(test-assert "Space activates" (control-key-activate? '((event . "keypress") (name . "space") (modifiers . #()))))
(test-assert "held key does not repeat actions"
  (not (control-key-activate? '((event . "keypress") (name . "Return") (repeat . #t)))))
(test-assert "modified Enter is not activation"
  (not (control-key-activate? '((event . "keypress") (name . "Return") (modifiers . #("ctrl"))))))
(test-assert "typed space is not activation"
  (not (control-key-activate? '((event . "text") (text . " ")))))
(define runner (test-runner-current))
(let* ((row (lambda (key) (layout-row key '() (layout-text (string-append key "-t") "x"))))
       (nodes (layout-column "list" '()
                             (layout-text "a" "a")
                             (row "b")
                             (layout-fill "bg" '#(0 0 0 1))
                             (scene-button-nodes "free" 0 0 10 10 "go" #t 'primary)))
       (children (assq-ref (car nodes) 'children)))
  (test-equal "container lists flow child roots in order, not backgrounds or unstyled nodes"
              #("a" "b") children)
  (test-equal "every adopted flow root of a multi-root child is listed" #("m1" "m2" "c")
              (assq-ref (car (layout-column "multi" '()
                                            (append (layout-text "m1" "1") (layout-text "m2" "2"))
                                            (layout-text "c" "3")))
                        'children)))
(test-end "controls")
(exit (if (zero? (test-runner-fail-count runner)) 0 1))
