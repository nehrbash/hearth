(define-module (hearth view-wire)
  #:use-module (ice-9 match)
  #:export (tree->json json->tree))

;; The JSON form of a drawn tree, for a view whose components run in another process:
;; {type, key, options: {name: value}, children: [node]}, or text: string for a text and for the name
;; of an icon or part. Colour, spacing and font size names become strings; nothing else that takes one
;; is a symbol. A tint is [colour name, opacity]. The host refuses input other than a press, and tips,
;; from another process, so they stay behind.

(define named-options '(fill border hover focus tone gap pad size))
(define home-options '(input tip autofocus capture))

(define (tree->json tree)
  (match tree
    ((type key options . rest)
     `(("type" . ,(symbol->string type)) ("key" . ,key)
       ("options" . ,(map (match-lambda
                            ((name . value)
                             (cons (symbol->string name)
                                   (match value
                                     ((? symbol?) (symbol->string value))
                                     (#((? symbol? tone) opacity) (vector (symbol->string tone) opacity))
                                     (_ value)))))
                          (filter (lambda (option) (not (memq (car option) home-options))) options)))
       ,(if (memq type '(text icon part))
            (cons "text" (car rest))
            (cons "children" (list->vector (map tree->json rest))))))))

(define (json->tree node)
  "The tree NODE describes. `check-tree' still has to say whether it is a valid one."
  (define (field name) (assoc-ref node name))
  (define (option entry)
    (let ((name (string->symbol (car entry))) (value (cdr entry)))
      (cons name
            (if (memq name named-options)
                (match value
                  ((? string?) (string->symbol value))
                  (#((? string? tone) opacity) (vector (string->symbol tone) opacity))
                  (_ value))
                value))))
  (let ((type (string->symbol (field "type"))))
    (cons* type (field "key") (map option (or (field "options") '()))
           (if (memq type '(text icon part))
               (list (field "text"))
               (map json->tree (vector->list (or (field "children") #())))))))
