(define-module (hearth view-tree)
  #:use-module ((hearth pure) #:select (immutable-record?))
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (make-view view? view-type view-source view-options view-children
            make-component component? component-id component-body register-component! forget-drawings!
            state-cell cell-ref cell-set! with-key without-keywords
            make-view-store expand-view verify-views
            expansion-tree expansion-actions expansion-inputs expansion-sources
            flex-options option-allowed? leaf-type?))

;; Turns components into a tree of plain data, (TYPE KEY OPTIONS . CHILDREN), with TYPE one of
;; row, column, scroll, overlay, box, text, icon, part, native and embed. It holds no procedure and no
;; colour value of the theme, so it can leave the process; actions stay here, listed by KEY.

;; (OPTION . FIELD) for the options that are fields of the renderer's `layout'.
(define flex-options
  '((align . align) (self . self) (justify . justify) (wrap . wrap) (grow . grow)
    (shrink . shrink) (basis . basis) (width . width) (height . height)
    (min-width . min_width) (min-height . min_height)
    (max-width . max_width) (max-height . max_height)))
(define option-groups
  '((flex key at glide enter leave)
    (box key at glide enter leave ease fill radius border)
    (container key at glide enter leave ease fill radius border gap pad hover focus lift press tip input autofocus
               capture)
    (text key at glide enter leave ease tone focus size weight family spacing overflow)
    (icon key at glide enter leave ease tone focus size filled)
    (part key at glide enter leave tone)
    (native key at glide enter leave tone)))
(define (option-allowed? group name)
  "Whether NAME is an option of GROUP: flex, box, container, text, icon, part or native."
  (->bool (or (assq name flex-options) (memq name (assq-ref option-groups group)))))

(define (leaf-type? type)
  "Whether what follows the options of a TYPE is one value rather than children."
  (memq type '(text icon part native embed)))

;; What it is (one of those types or a component), where it was written, its options, and its
;; children or, for a component, its arguments.
(define-record-type <view>
  (make-view type source options children) view?
  (type view-type) (source view-source) (options view-options) (children view-children))

(define-record-type <component>
  (make-component id body) component?
  (id component-id)      ; (MODULE NAME), the same after a redefinition
  (body component-body))

(define definitions 0)
(define (register-component! id body)
  (set! definitions (+ 1 definitions))
  (make-component id body))
(define (forget-drawings!)
  "Run every body at the next render. Call it after redefining a procedure that components use."
  (set! definitions (+ 1 definitions)))

(define (with-key key view)
  (and (view? view)
       (make-view (view-type view) (view-source view)
                  (acons 'key key (view-options view)) (view-children view))))

;; Whether A can stand for B. Data is compared by value; anything that could change behind our
;; back, or that hides what it holds, only equals itself.
(define (same? a b)
  (cond ((eq? a b) #t)
        ((pair? a) (and (pair? b) (same? (car a) (car b)) (same? (cdr a) (cdr b))))
        ((vector? a)
         (and (vector? b) (= (vector-length a) (vector-length b))
              (let loop ((i 0))
                (or (= i (vector-length a))
                    (and (same? (vector-ref a i) (vector-ref b i)) (loop (+ i 1)))))))
        ((view? a)
         (and (view? b) (same? (view-type a) (view-type b)) (same? (view-children a) (view-children b))
              (same? (view-options a) (view-options b)) (same? (view-source a) (view-source b))))
        ((immutable-record? a)
         (and (struct? b) (eq? (struct-vtable a) (struct-vtable b))
              (every (lambda (i) (same? (struct-ref a i) (struct-ref b i)))
                     (iota (length (record-type-fields (struct-vtable a)))))))
        ((or (string? a) (number? a) (char? a)) (equal? a b))
        (else #f)))

;;; State

(define-record-type <cell> (make-cell value version) cell?
  (value cell-value set-cell-value!) (version cell-version set-cell-version!))

;; One use of a component. TREE is its output with the components inside it still <instance>s;
;; OUTPUT has theirs filled in.
(define-record-type <instance>
  (make-instance id component view cells reads tree actions sources output checked clean?) instance?
  (id instance-id)                                 ; (DEPTH . KEY)
  (component instance-component) (view instance-view)
  (cells instance-cells set-instance-cells!)       ; (NAME . CELL)
  (reads instance-reads set-instance-reads!)       ; (CELL . VERSION)
  (tree instance-tree set-instance-tree!)
  (actions instance-actions set-instance-actions!) ; (KEY press|input . ACTION), its own nodes only
  (sources instance-sources set-instance-sources!) ; (KEY NAME . SOURCE), likewise
  (output instance-output set-instance-output!)
  (checked instance-checked set-instance-checked!) ; the render that last asked whether it is
  (clean? instance-clean? set-instance-clean!))    ; clean, and the answer

(define (new-instance id component view)
  (make-instance id component view '() '() #f '() '() #f #f #f))

(define-record-type <store> (%make-store root instances serial definitions) store?
  (root store-root set-store-root!)                ; the outermost instance last committed
  (instances store-instances set-store-instances!) ; those under it, by id
  (serial store-serial set-store-serial!)
  (definitions store-definitions set-store-definitions!))
(define (make-view-store) (%make-store #f (make-hash-table) 0 #f))

;; The instance whose body is running, and the one it replaces, or #f.
(define current-instance (make-parameter #f))
(define current-previous (make-parameter #f))
(define drawing? (make-parameter #f))

(define (state-cell name init)
  (let ((instance (current-instance)) (previous (current-previous)))
    (unless instance (error "with-state is only available in a component" name))
    (when (assq name (instance-cells instance)) (error "A component declares this state twice" name))
    (let ((cell (or (and previous (assq-ref (instance-cells previous) name)) (make-cell (init) 0))))
      (set-instance-cells! instance (acons name cell (instance-cells instance)))
      cell)))

;; Whoever reads a cell while drawing depends on it, even when another component owns it.
(define (cell-ref cell)
  (let ((instance (current-instance)))
    (when (and instance (not (assq cell (instance-reads instance))))
      (set-instance-reads! instance (acons cell (cell-version cell) (instance-reads instance)))))
  (cell-value cell))

(define (cell-set! cell value)
  (when (drawing?) (error "State cannot change while views are drawn"))
  (set-cell-value! cell value)
  (set-cell-version! cell (+ 1 (cell-version cell))))

;;; Keys

(define (part->string value) (if (string? value) value (object->string value display)))

;; An item's own key as one path segment, which no position or other item can equal.
(define (key-segment value)
  (let ((text (part->string value)))
    (if (string-index text (char-set #\~ #\/))
        (string-concatenate
          (cons "=" (map (lambda (c) (case c ((#\~) "~0") ((#\/) "~1") (else (string c)))) (string->list text))))
        (string-append "=" text))))

(define (place children key)
  "CHILDREN as (KEY . VIEW). A child keeps its position's key whether or not its siblings are drawn."
  (let loop ((children children) (index 0) (placed '()))
    (match children
      (() (reverse placed))
      ((child . rest)
       (let ((child-key (lambda (part) (string-append key "/" part))))
         (loop rest (+ index 1)
               (cond ((view? child)
                      (let ((own (assq 'key (view-options child))))
                        (acons (child-key (if own (key-segment (cdr own)) (number->string index))) child placed)))
                     ((pair? child)
                      (append-reverse (place child (child-key (number->string index))) placed))
                     ((or (not child) (null? child) (unspecified? child)) placed)
                     (else (error "Not a view" child)))))))))

(define (check-distinct! children)
  (when (any (match-lambda ((_ . view) (assq 'key (view-options view)))) children)
    (let ((seen (make-hash-table)))
      (for-each (match-lambda
                  ((key . view)
                   (when (hash-ref seen key)
                     (error "Two items share a key" (assq-ref (view-options view) 'key) (view-source view)))
                   (hash-set! seen key #t)))
                children))))

;;; Expansion

(define-record-type <expansion> (make-expansion root) expansion?
  (root expansion-root))
(define (expansion-tree expansion) (instance-output (expansion-root expansion)))

(define (nested tree)
  "The instances in TREE that are not inside another."
  (match tree
    ((? instance? instance) (list instance))
    ((type _ _ . children) (if (leaf-type? type) '() (append-map nested children)))))
(define (gather field root)
  (let loop ((instance root) (rest '()))
    (append (field instance) (fold-right loop rest (nested (instance-tree instance))))))
(define (gather-actions kind expansion)
  (filter-map (match-lambda ((key a-kind . action) (and (eq? kind a-kind) (cons key action))))
              (gather instance-actions (expansion-root expansion))))
(define (expansion-actions expansion)
  "(KEY . ACTION) for each node that can be pressed."
  (gather-actions 'press expansion))
(define (expansion-inputs expansion)
  "(KEY . ACTION) for each node that takes other events."
  (gather-actions 'input expansion))
(define (expansion-sources expansion)
  "(KEY COMPONENT . SOURCE) for each node: the component and form that drew it."
  (gather instance-sources (expansion-root expansion)))

(define (filled tree)
  (match tree
    ((? instance? instance) (instance-output instance))
    ((type key options . children)
     (if (leaf-type? type) tree (cons* type key options (map filled children))))))

;; When set, each render is repeated without any reuse and must give the same tree.
(define verify-views (make-parameter #f))

(define* (expand-view view #:key (key "view") (store (make-view-store)))
  "Run the components of VIEW, whose nodes all start with KEY. STORE keeps their state and output;
it is left as it was when a body fails."
  (define (expand-root reuse?)
    (define serial (+ 1 (store-serial store)))
    (define instances (store-instances store))

    (define (own-clean? instance)
      (every (match-lambda ((cell . version) (eqv? version (cell-version cell)))) (instance-reads instance)))
    (define (clean? instance)
      (unless (eqv? serial (instance-checked instance))
        (set-instance-checked! instance serial)
        (set-instance-clean! instance (and (own-clean? instance) (every clean? (nested (instance-tree instance))))))
      (instance-clean? instance))

    (define (complete! instance tree)
      (set-instance-tree! instance tree)
      (set-instance-output! instance (filled tree))
      instance)

    ;; INSTANCE with only the changed components inside it run again: its own nodes hold nothing
    ;; of theirs but their place.
    (define (refresh instance)
      (let ((new (new-instance (instance-id instance) (instance-component instance) (instance-view instance))))
        (set-instance-cells! new (instance-cells instance))
        (set-instance-reads! new (instance-reads instance))
        (set-instance-actions! new (instance-actions instance))
        (set-instance-sources! new (instance-sources instance))
        (complete! new
          (let again ((tree (instance-tree instance)))
            (match tree
              ((? instance? inner)
               (match (instance-id inner)
                 ((depth . key) (if (clean? inner) inner (expand-component (instance-view inner) key depth)))))
              ((type key options . children)
               (if (leaf-type? type) tree (cons* type key options (map again children)))))))))

    (define (expand-component view key depth)
      (let* ((id (cons depth key)) (component (view-type view)) (found (hash-ref instances id))
             (previous (and found (equal? (component-id component) (component-id (instance-component found))) found)))
        (cond
          ((and reuse? previous (same? view (instance-view previous)) (own-clean? previous))
           (if (clean? previous) previous (refresh previous)))
          (else
           (let* ((instance (new-instance id component view))
                  (body (parameterize ((current-instance instance) (current-previous previous))
                          (apply (component-body component) (view-children view)))))
             (unless (view? body) (error "A component must return one view" (component-id component) body))
             (complete! instance
               (expand (if (null? (view-options view)) body
                           (make-view (view-type body) (view-source body)
                                      (append (alist-delete 'key (view-options view)) (view-options body))
                                      (view-children body)))
                       key (+ depth 1) instance)))))))

    (define (expand view key depth owner)
      (if (component? (view-type view))
          (expand-component view key depth)
          (let* ((options (view-options view)) (press (assq-ref options 'press)) (input (assq-ref options 'input)))
            (set-instance-sources! owner
              (cons (cons* key (component-id (instance-component owner)) (view-source view)) (instance-sources owner)))
            (when input (set-instance-actions! owner (acons key (cons 'input input) (instance-actions owner))))
            (when press (set-instance-actions! owner (acons key (cons 'press press) (instance-actions owner))))
            (cons* (view-type view) key
                   ;; The first of an option's values counts; an element's defaults come last.
                   (delete-duplicates
                     (filter-map (match-lambda
                                   (('key . _) #f)
                                   (((and name (or 'press 'input)) . action) (and action (cons name #t)))
                                   (option option))
                                 options)
                     (lambda (a b) (eq? (car a) (car b))))
                   (cond
                      ((eq? 'text (view-type view))
                       (list (string-concatenate (map part->string (view-children view)))))
                      ((leaf-type? (view-type view)) (view-children view))
                      (else
                       (let ((children (place (view-children view) key)))
                         (check-distinct! children)
                         (map (match-lambda ((key . child) (expand child key 0 owner))) children))))))))

    (set-store-serial! store serial)
    (parameterize ((drawing? #t)) (expand-component outermost key 0)))

  (define (commit! root)
    (unless (eq? root (store-root store))
      (let ((instances (make-hash-table)))
        (let loop ((instance root))
          (hash-set! instances (instance-id instance) instance)
          (for-each loop (nested (instance-tree instance))))
        (set-store-root! store root)
        (set-store-instances! store instances)))
    (set-store-definitions! store definitions))

  (define (comparable root)
    (cons (instance-output root)
          (map (match-lambda ((key kind . action) (list key kind (if (procedure? action) 'procedure action))))
               (gather instance-actions root))))

  ;; An element on its own is drawn by a component, so that every node has an owner.
  (define outermost (if (component? (view-type view)) view (make-view bare #f '() (list view))))

  (when (drawing?) (error "A component cannot render a view of its own; return it instead"))
  (when (string-index key #\/) (error "A view's key cannot hold /" key))
  (let ((root (expand-root (eqv? definitions (store-definitions store)))))
    (commit! root)
    (when (verify-views)
      (unless (equal? (comparable root) (comparable (expand-root #f)))
        (error "A component reads something it was not given" key)))
    (make-expansion root)))

(define bare (make-component '(#f #f) identity))

(define (without-keywords arguments)
  (match arguments
    (() '())
    (((? keyword?) _ . rest) (without-keywords rest))
    ((argument . rest) (cons argument (without-keywords rest)))))
