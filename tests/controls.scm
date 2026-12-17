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
(let* ((nodes (layout-scroll "list" '((grow . 1) (gap . 4))
                             (layout-text "row" "hello")))
       (root (car nodes))
       (layout (assq-ref root 'layout)))
  (test-equal "scroll container marks its layout" "scroll" (assq-ref layout 'overflow))
  (test-equal "scroll container is a column" "column" (assq-ref layout 'direction))
  (test-equal "scroll container keeps caller style" 1 (assq-ref layout 'grow))
  (test-equal "scroll container adopts children" "list" (assq-ref (cadr nodes) 'parent)))
(let* ((image '((width . 2) (height . 1) (rgba . #(0 0 0 255 255 255 255 255))))
       (node (car (layout-image "thumb" image #:style '((width . 96))))))
  (test-equal "image is an image node" "image" (assq-ref node 'kind))
  (test-equal "image carries its layout" 96 (assq-ref (assq-ref node 'layout) 'width))
  (test-assert "image needs no bounds" (not (assq 'bounds node))))
(let ((hinted (with-scroll (layout-scroll "list" '() (layout-text "row" "hi")) "offset" 3
                           #:pixels 40)))
  (test-equal "scroll hint lands on the container" 40
              (assq-ref (assq-ref (car hinted) 'scroll) 'pixels))
  (test-equal "scroll hint keeps the children" 2 (length hinted)))
(test-end "controls")
(exit (if (zero? (test-runner-fail-count runner)) 0 1))
