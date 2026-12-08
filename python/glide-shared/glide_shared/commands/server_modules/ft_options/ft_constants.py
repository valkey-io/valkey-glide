# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0


class CommandNames:
    """
    Command name constants for vector search.
    """

    FT_CREATE = "FT.CREATE"
    FT_DROPINDEX = "FT.DROPINDEX"
    FT_LIST = "FT._LIST"
    FT_SEARCH = "FT.SEARCH"
    FT_INFO = "FT.INFO"
    FT_ALIASADD = "FT.ALIASADD"
    """`FT.ALIASADD` is deprecated and will be removed in the next major release."""
    FT_ALIASDEL = "FT.ALIASDEL"
    """`FT.ALIASDEL` is deprecated and will be removed in the next major release."""
    FT_ALIASUPDATE = "FT.ALIASUPDATE"
    """`FT.ALIASUPDATE` is deprecated and will be removed in the next major release."""
    FT_EXPLAIN = "FT.EXPLAIN"
    """`FT.EXPLAIN` is deprecated and will be removed in the next major release."""
    FT_EXPLAINCLI = "FT.EXPLAINCLI"
    """`FT.EXPLAINCLI` is deprecated and will be removed in the next major release."""
    FT_AGGREGATE = "FT.AGGREGATE"
    FT_PROFILE = "FT.PROFILE"
    """`FT.PROFILE` is deprecated and will be removed in the next major release."""
    FT_ALIASLIST = "FT._ALIASLIST"
    """`FT._ALIASLIST` is deprecated and will be removed in the next major release."""
    FT_HYBRID = "FT.HYBRID"
    FT_CURSOR = "FT.CURSOR"


class FtCreateKeywords:
    """
    Keywords used in the FT.CREATE command.
    """

    SCHEMA = "SCHEMA"
    AS = "AS"
    SORTABLE = "SORTABLE"
    """`SORTABLE` is deprecated and will be removed in the next major release."""
    FILTER = "FILTER"
    ON = "ON"
    PREFIX = "PREFIX"
    SEPARATOR = "SEPARATOR"
    CASESENSITIVE = "CASESENSITIVE"
    DIM = "DIM"
    DISTANCE_METRIC = "DISTANCE_METRIC"
    TYPE = "TYPE"
    INITIAL_CAP = "INITIAL_CAP"
    M = "M"
    EF_CONSTRUCTION = "EF_CONSTRUCTION"
    EF_RUNTIME = "EF_RUNTIME"
    SCORE = "SCORE"
    SCORE_FIELD = "SCORE_FIELD"
    LANGUAGE = "LANGUAGE"
    SKIPINITIALSCAN = "SKIPINITIALSCAN"
    MINSTEMSIZE = "MINSTEMSIZE"
    WITHOFFSETS = "WITHOFFSETS"
    """`WITHOFFSETS` is deprecated and will be removed in the next major release."""
    NOOFFSETS = "NOOFFSETS"
    NOSTOPWORDS = "NOSTOPWORDS"
    STOPWORDS = "STOPWORDS"
    PUNCTUATION = "PUNCTUATION"
    NOSTEM = "NOSTEM"
    WITHSUFFIXTRIE = "WITHSUFFIXTRIE"
    NOSUFFIXTRIE = "NOSUFFIXTRIE"
    WEIGHT = "WEIGHT"
    """`WEIGHT` is deprecated and will be removed in the next major release."""


class FtSearchKeywords:
    """
    Keywords used in the FT.SEARCH command.
    """

    RETURN = "RETURN"
    TIMEOUT = "TIMEOUT"
    PARAMS = "PARAMS"
    LIMIT = "LIMIT"
    COUNT = "COUNT"
    AS = "AS"
    NOCONTENT = "NOCONTENT"
    DIALECT = "DIALECT"
    """`DIALECT` is deprecated and will be removed in the next major release."""
    VERBATIM = "VERBATIM"
    INORDER = "INORDER"
    SLOP = "SLOP"
    SORTBY = "SORTBY"
    ASC = "ASC"
    DESC = "DESC"
    WITHSORTKEYS = "WITHSORTKEYS"
    WITHSCORES = "WITHSCORES"
    SCORER = "SCORER"
    """`SCORER` is deprecated and will be removed in the next major release."""
    ALLSHARDS = "ALLSHARDS"
    SOMESHARDS = "SOMESHARDS"
    CONSISTENT = "CONSISTENT"
    INCONSISTENT = "INCONSISTENT"
    INKEYS = "INKEYS"


class FtAggregateKeywords:
    """
    Keywords used in the FT.AGGREGATE command.
    """

    LIMIT = "LIMIT"
    FILTER = "FILTER"
    GROUPBY = "GROUPBY"
    REDUCE = "REDUCE"
    AS = "AS"
    SORTBY = "SORTBY"
    MAX = "MAX"
    APPLY = "APPLY"
    LOAD = "LOAD"
    TIMEOUT = "TIMEOUT"
    PARAMS = "PARAMS"
    VERBATIM = "VERBATIM"
    INORDER = "INORDER"
    SLOP = "SLOP"
    DIALECT = "DIALECT"
    """`DIALECT` is deprecated and will be removed in the next major release."""
    BY = "BY"
    ADDSCORES = "ADDSCORES"
    SCORER = "SCORER"
    """`SCORER` is deprecated and will be removed in the next major release."""
    WITHCURSOR = "WITHCURSOR"
    COUNT = "COUNT"
    MAXIDLE = "MAXIDLE"


class FtAggregateReducerKeywords:
    """
    Reducer function names used with the REDUCE clause of the FT.AGGREGATE command.
    """

    TOLIST = "TOLIST"
    FIRST_VALUE = "FIRST_VALUE"
    RANDOM_SAMPLE = "RANDOM_SAMPLE"


class FtHybridKeywords:
    """
    Keywords used in the FT.HYBRID command.
    """

    SEARCH = "SEARCH"
    VSIM = "VSIM"
    SCORER = "SCORER"
    """`SCORER` is deprecated and will be removed in the next major release."""
    YIELD_SCORE_AS = "YIELD_SCORE_AS"
    KNN = "KNN"
    RANGE = "RANGE"
    K = "K"
    EF_RUNTIME = "EF_RUNTIME"
    FILTER = "FILTER"
    POLICY = "POLICY"
    COMBINE = "COMBINE"
    RRF = "RRF"
    LINEAR = "LINEAR"
    FUNCTION = "FUNCTION"
    CONSTANT = "CONSTANT"
    WINDOW = "WINDOW"
    ALPHA = "ALPHA"
    BETA = "BETA"
    EXPR = "EXPR"
    LOCALONLY = "LOCALONLY"
    """`LOCALONLY` is deprecated and will be removed in the next major release."""
    WITHCURSOR = "WITHCURSOR"
    COUNT = "COUNT"
    MAXIDLE = "MAXIDLE"
    PARAMS = "PARAMS"
    DIALECT = "DIALECT"
    """`DIALECT` is deprecated and will be removed in the next major release."""
    TIMEOUT = "TIMEOUT"


class FtProfileKeywords:
    """
    Keywords used in the FT.PROFILE command.

    Deprecated: `FT.PROFILE` is deprecated and will be removed in the next major release.
    """

    QUERY = "QUERY"
    LIMITED = "LIMITED"


class FtCursorKeywords:
    """
    Keywords used in the FT.CURSOR command.
    """

    READ = "READ"
    DEL = "DEL"
    COUNT = "COUNT"
