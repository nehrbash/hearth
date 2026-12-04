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
(test-end "controls")
(exit (if (zero? (test-runner-fail-count runner)) 0 1))
