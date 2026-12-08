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
    # TODO #8014: Remove FT.ALIASADD in the next major release.
    FT_ALIASADD = "FT.ALIASADD"
    """`FT.ALIASADD` is deprecated and will be removed in the next major release."""
    # TODO #8014: Remove FT.ALIASDEL in the next major release.
    FT_ALIASDEL = "FT.ALIASDEL"
    """`FT.ALIASDEL` is deprecated and will be removed in the next major release."""
    # TODO #8014: Remove FT.ALIASUPDATE in the next major release.
    FT_ALIASUPDATE = "FT.ALIASUPDATE"
    """`FT.ALIASUPDATE` is deprecated and will be removed in the next major release."""
    # TODO #8014: Remove FT.EXPLAIN in the next major release.
    FT_EXPLAIN = "FT.EXPLAIN"
    """`FT.EXPLAIN` is deprecated and will be removed in the next major release."""
    # TODO #8014: Remove FT.EXPLAINCLI in the next major release.
    FT_EXPLAINCLI = "FT.EXPLAINCLI"
    """`FT.EXPLAINCLI` is deprecated and will be removed in the next major release."""
    FT_AGGREGATE = "FT.AGGREGATE"
    # TODO #8014: Remove FT.PROFILE in the next major release.
    FT_PROFILE = "FT.PROFILE"
    """`FT.PROFILE` is deprecated and will be removed in the next major release."""
    # TODO #8014: Remove FT._ALIASLIST in the next major release.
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
    # TODO #8014: Remove SORTABLE in the next major release.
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
    # TODO #8014: Remove WITHOFFSETS in the next major release.
    WITHOFFSETS = "WITHOFFSETS"
    """`WITHOFFSETS` is deprecated and will be removed in the next major release."""
    NOOFFSETS = "NOOFFSETS"
    NOSTOPWORDS = "NOSTOPWORDS"
    STOPWORDS = "STOPWORDS"
    PUNCTUATION = "PUNCTUATION"
    NOSTEM = "NOSTEM"
    WITHSUFFIXTRIE = "WITHSUFFIXTRIE"
    NOSUFFIXTRIE = "NOSUFFIXTRIE"
    # TODO #8014: Remove WEIGHT in the next major release.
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
    # TODO #8014: Remove DIALECT in the next major release.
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
    # TODO #8014: Remove SCORER in the next major release.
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
    # TODO #8014: Remove DIALECT in the next major release.
    DIALECT = "DIALECT"
    """`DIALECT` is deprecated and will be removed in the next major release."""
    BY = "BY"
    ADDSCORES = "ADDSCORES"
    # TODO #8014: Remove SCORER in the next major release.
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
    # TODO #8014: Remove SCORER in the next major release.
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
    # TODO #8014: Remove LOCALONLY in the next major release.
    LOCALONLY = "LOCALONLY"
    """`LOCALONLY` is deprecated and will be removed in the next major release."""
    WITHCURSOR = "WITHCURSOR"
    COUNT = "COUNT"
    MAXIDLE = "MAXIDLE"
    PARAMS = "PARAMS"
    # TODO #8014: Remove DIALECT in the next major release.
    DIALECT = "DIALECT"
    """`DIALECT` is deprecated and will be removed in the next major release."""
    TIMEOUT = "TIMEOUT"


# TODO #8014: Remove FtProfileKeywords in the next major release.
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
