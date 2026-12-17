(define-module (hearth config)
  #:use-module (ice-9 match)
  #:export (config-file config-load!))

(define (config-file dir) (string-append dir "/config.scm"))

(define loaded (make-hash-table))

(define (takes-one-argument? procedure)
  (match (procedure-minimum-arity procedure)
    ((required optional rest?) (and (<= required 1) (or rest? (>= (+ required optional) 1))))
    (_ #f)))

(define (load-config-module file)
  (save-module-excursion
    (lambda ()
      (set-current-module (make-fresh-user-module))
      (primitive-load file)
      (current-module))))

(define (extend-paths! root)
  (let ((scheme (string-append root "/scheme")) (ccache (string-append root "/ccache")))
    (when (file-exists? scheme) (set! %load-path (cons scheme %load-path)))
    (when (file-exists? ccache) (set! %load-compiled-path (cons ccache %load-compiled-path)))))

;; Loads DIR/config.scm and calls its exported configure! once per directory.
;; An absent DIR is the neutral default and returns #f. A DIR without config.scm,
;; or one whose config fails, raises, so a broken config never passes for an
;; absent one. configure! receives DIR when it takes an argument.
(define (config-load! dir)
  (and dir (file-exists? dir)
       (or (file-exists? (config-file dir))
           (error "Config root has no config.scm" dir))
       (let ((root (canonicalize-path dir)))
         (unless (hash-ref loaded root)
           (extend-paths! root)
           (let* ((module (load-config-module (config-file root)))
                  (variable (module-variable module 'configure!))
                  (configure (and variable (variable-bound? variable) (variable-ref variable))))
             (unless (procedure? configure)
               (error "config.scm must export configure!" root))
             (hash-set! loaded root #t)
             (if (takes-one-argument? configure) (configure root) (configure))))
         #t)))
